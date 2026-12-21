//! Native RPC handlers for `server.*`, `provider.*`, `stats.*`, `studio.*`,
//! `economy.*`, `editor.*`, `uiSync.*`, `device.*`, and `computer.*`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::external_mcp_bridge as bridge;
use chrono::{DateTime, Datelike, Timelike, Utc};
use saint_providers::generic_cli::{
    all_provider_statuses_with_instances, default_models_for_provider,
    default_providers_settings_json,
};
use saint_sqlite::repo_features::ExternalMcpIntegrationRecord;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::{
    keybindings::{
        decode_keybinding_rule, default_resolved_keybindings, KeybindingEdit, KeybindingsState,
        KeybindingsWriteError, KEYBINDING_INVALID_RULE_DETAIL,
    },
    rpc::{spawn_broadcast_stream, spawn_snapshot_broadcast_stream},
    rpc_ws::{encode_chunk, RpcError, RpcOutcome},
    AppState,
};

/// The Codex runtime a voice request authenticates through: an existing, enabled
/// Codex instance, its CODEX_HOME, its configured CLI, and the request's cwd.
fn voice_codex_target(
    state: &AppState,
    payload: &Value,
) -> Result<crate::voice_transcription::VoiceCodexTarget, RpcError> {
    let settings = load_settings(state);
    let instance_id =
        crate::voice_transcription::resolve_voice_instance(&settings, payload, |p, i| {
            provider_instance_enabled(&settings, p, i)
        })?;
    let codex_home = codex_home(&settings, &instance_id).map_err(RpcError::new)?;
    let (binary, _) = super::orchestration::resolve_configured_binary(state, "codex", &instance_id)
        .ok_or_else(|| RpcError::new("Codex CLI is not installed on this host."))?;
    Ok(crate::voice_transcription::VoiceCodexTarget {
        instance_id,
        binary,
        codex_home,
        cwd: crate::voice_transcription::voice_cwd(payload, &state.config.home_dir),
    })
}

pub(crate) fn codex_home(
    settings: &Value,
    instance: &str,
) -> Result<Option<PathBuf>, &'static str> {
    let provider = &settings["providers"]["codex"];
    let profile = &settings["providerInstances"][instance];
    let config = &profile["config"];
    let path = |value: &Value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(saint_providers::generic_cli::expand_tilde)
    };
    if config["enabled"] == false
        || profile["enabled"] == false
        || (profile["enabled"].is_null() && provider["enabled"] == false)
    {
        return Err("Codex is disabled.");
    }
    if !profile["driver"].is_null() && profile["driver"] != "codex" {
        return Err("Invalid Codex instance.");
    }
    if let Some(home) =
        path(&config["homePath"]).or_else(|| path(&config["environment"]["CODEX_HOME"]))
    {
        return Ok(Some(home));
    }
    let account_id = if instance == "codex" {
        provider["selectedAccountId"].as_str().unwrap_or("default")
    } else {
        config["accountId"]
            .as_str()
            .or_else(|| instance.strip_prefix("codex_"))
            .ok_or("Unknown Codex profile home.")?
    };
    if account_id == "default" && instance == "codex" {
        return Ok(path(&provider["homePath"]));
    }
    // A missing account must never silently run against the default login.
    let account = provider["accounts"]
        .as_array()
        .and_then(|accounts| accounts.iter().find(|a| a["id"] == account_id))
        .ok_or("Unknown Codex account.")?;
    if account["enabled"] == false {
        return Err("Codex account is disabled.");
    }
    path(&account["homePath"])
        .or_else(|| path(&account["shadowHomePath"]))
        .map(Some)
        .ok_or("Codex account has no configured home.")
}

fn codex_models(rows: &[Value]) -> Vec<Value> {
    fn field<'a>(row: &'a Value, keys: &[&str]) -> Option<&'a str> {
        keys.iter()
            .filter_map(|k| row[*k].as_str())
            .map(str::trim)
            .find(|s| !s.is_empty())
    }
    let mut seen = std::collections::HashSet::new();
    let mut models = Vec::new();
    for row in rows {
        let Some(slug) = field(row, &["id", "slug", "model"]) else {
            continue;
        };
        if row["hidden"] == true || !seen.insert(slug) {
            continue;
        }
        let name = field(row, &["name", "displayName", "display_name"]).unwrap_or(slug);
        let mut model = json!({ "slug": slug, "name": name });
        let mut efforts = Vec::new();
        let mut levels = std::collections::HashSet::new();
        if let Some(entries) = row
            .get("supportedReasoningEfforts")
            .or_else(|| row.get("supported_reasoning_efforts"))
            .and_then(Value::as_array)
        {
            for entry in entries {
                let Some(level) = entry
                    .as_str()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .or_else(|| field(entry, &["reasoningEffort", "reasoning_effort", "value"]))
                else {
                    continue;
                };
                if levels.insert(level) {
                    let mut descriptor = json!({ "value": level });
                    if let Some(text) = field(entry, &["description", "label"]) {
                        descriptor["description"] = json!(text);
                    }
                    efforts.push(descriptor);
                }
            }
        }
        if !efforts.is_empty() {
            model["supportedReasoningEfforts"] = Value::Array(efforts);
        }
        if let Some(level) = field(row, &["defaultReasoningEffort", "default_reasoning_effort"])
            .filter(|level| levels.contains(level))
        {
            model["defaultReasoningEffort"] = json!(level);
        }
        let fast = [
            "supportsFastMode",
            "supports_fast_mode",
            "fastMode",
            "fast_mode",
            "fastServiceTier",
            "fast_service_tier",
        ]
        .iter()
        .find_map(|k| row[*k].as_bool());
        if let Some(fast) = fast {
            model["supportsFastMode"] = json!(fast);
        } else if row
            .get("additionalSpeedTiers")
            .or_else(|| row.get("additional_speed_tiers"))
            .and_then(Value::as_array)
            .is_some_and(|tiers| {
                tiers
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|s| s.trim().eq_ignore_ascii_case("fast"))
            })
        {
            model["supportsFastMode"] = json!(true);
        }
        models.push(model);
    }
    models
}

fn default_server_settings_json() -> Value {
    json!({
        "enableAssistantStreaming": true,
        "enableProviderUpdateChecks": true,
        "backgroundCompactionEnabled": false,
        "keepAwakeMode": "off",
        "lowerProviderProcessPriority": true,
        "defaultThreadEnvMode": "local",
        "addProjectBaseDirectory": "",
        "githubInboxIncludeUpstreams": false,
        "sidechatExpiry": "1h",
        "sourceControlWritingStyle": "repository",
        "sourceControlCustomInstructions": "",
        "textGenerationModelSelection": {
            "instanceId": "codex",
            "provider": "codex",
            "model": "gpt-6-luna",
        },
        "providers": default_providers_settings_json(),
        "providerInstances": {},
        "skills": { "disabled": [] },
    })
}

fn normalize_loaded_settings(raw: Value) -> (Value, u64) {
    let mut base = default_server_settings_json();
    let mut revision: u64 = 0;

    if let Some(obj) = raw.as_object() {
        // Canonical v1.5.12 envelope: { "migrationVersion": 3, "revision": N, "settings": { ... } }
        if let Some(inner) = obj.get("settings").filter(|v| v.is_object()) {
            revision = obj.get("revision").and_then(Value::as_u64).unwrap_or(0);
            deep_merge(&mut base, inner.clone());
            // Reconcile any fields accidentally written at top-level by earlier v1.6.x builds.
            let mut stray = serde_json::Map::new();
            for (k, v) in obj {
                if !matches!(k.as_str(), "migrationVersion" | "revision" | "settings") {
                    stray.insert(k.clone(), v.clone());
                }
            }
            if !stray.is_empty() {
                deep_merge(&mut base, Value::Object(stray));
            }
        } else {
            deep_merge(&mut base, raw);
        }
    }

    // Ensure opencode serverPasswordConfigured reflects any persisted secret.
    if let Some(oc) = base
        .pointer_mut("/providers/opencode")
        .and_then(Value::as_object_mut)
    {
        if oc
            .get("serverPassword")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        {
            oc.insert("serverPasswordConfigured".into(), json!(true));
        }
    }

    // Migrate removed `kilo` provider references to `opencode` so Settings decode never fails.
    if base
        .pointer("/textGenerationModelSelection/provider")
        .and_then(Value::as_str)
        == Some("kilo")
    {
        base["textGenerationModelSelection"] = json!({
            "instanceId": "codex",
            "provider": "codex",
            "model": "gpt-6-luna",
        });
    }
    if let Some(providers_obj) = base.get_mut("providers").and_then(Value::as_object_mut) {
        providers_obj.remove("kilo");
    }
    if let Some(instances_obj) = base
        .get_mut("providerInstances")
        .and_then(Value::as_object_mut)
    {
        instances_obj.retain(|_, v| v.get("driver").and_then(Value::as_str) != Some("kilo"));
    }

    (base, revision)
}

pub fn redact_settings_for_client(mut settings: Value) -> Value {
    if let Some(oc) = settings
        .pointer_mut("/providers/opencode")
        .and_then(Value::as_object_mut)
    {
        let has_pw = oc
            .remove("serverPassword")
            .and_then(|v| v.as_str().map(|s| !s.trim().is_empty()))
            .unwrap_or(false);
        let already = oc
            .get("serverPasswordConfigured")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        oc.insert("serverPasswordConfigured".into(), json!(has_pw || already));
    }
    if let Some(instances) = settings
        .get_mut("providerInstances")
        .and_then(Value::as_object_mut)
    {
        for inst in instances.values_mut() {
            if let Some(cfg) = inst.get_mut("config").and_then(Value::as_object_mut) {
                let has_pw = cfg
                    .remove("serverPassword")
                    .and_then(|v| v.as_str().map(|s| !s.trim().is_empty()))
                    .unwrap_or(false);
                if has_pw {
                    cfg.insert("serverPasswordConfigured".into(), json!(true));
                }
            }
            if let Some(env_arr) = inst.get_mut("environment").and_then(Value::as_array_mut) {
                for entry in env_arr.iter_mut() {
                    if entry.get("sensitive").and_then(Value::as_bool) == Some(true) {
                        if let Some(obj) = entry.as_object_mut() {
                            obj.insert("value".into(), json!(""));
                            obj.insert("valueRedacted".into(), json!(true));
                        }
                    }
                }
            }
        }
    }
    settings
}

fn preserve_redacted_instance_secrets(current: &Value, next_instances: &mut Value) {
    let Some(next_map) = next_instances.as_object_mut() else {
        return;
    };
    let Some(curr_map) = current.get("providerInstances").and_then(Value::as_object) else {
        return;
    };
    for (inst_id, next_inst) in next_map.iter_mut() {
        let Some(curr_inst) = curr_map.get(inst_id) else {
            continue;
        };
        if let (Some(next_env), Some(curr_env)) = (
            next_inst
                .get_mut("environment")
                .and_then(Value::as_array_mut),
            curr_inst.get("environment").and_then(Value::as_array),
        ) {
            for item in next_env.iter_mut() {
                if item.get("valueRedacted").and_then(Value::as_bool) == Some(true) {
                    if let Some(name) = item.get("name").and_then(Value::as_str) {
                        if let Some(prev) = curr_env
                            .iter()
                            .find(|e| e.get("name").and_then(Value::as_str) == Some(name))
                        {
                            if let Some(prev_val) = prev.get("value").cloned() {
                                if let Some(obj) = item.as_object_mut() {
                                    obj.insert("value".into(), prev_val);
                                    obj.remove("valueRedacted");
                                }
                            }
                        }
                    }
                }
            }
        }
        if let (Some(next_cfg), Some(curr_cfg)) = (
            next_inst.get_mut("config").and_then(Value::as_object_mut),
            curr_inst.get("config").and_then(Value::as_object),
        ) {
            if !next_cfg.contains_key("serverPassword")
                && next_cfg
                    .get("serverPasswordConfigured")
                    .and_then(Value::as_bool)
                    == Some(true)
            {
                if let Some(prev_pw) = curr_cfg.get("serverPassword").cloned() {
                    next_cfg.insert("serverPassword".into(), prev_pw);
                }
            }
        }
    }
}

pub fn load_settings(state: &AppState) -> Value {
    if let Ok(guard) = state.settings_cache.read() {
        if let Some(cached) = guard.as_ref() {
            return cached.clone();
        }
    }
    let loaded = std::fs::read_to_string(&state.config.settings_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .map(|raw| normalize_loaded_settings(raw).0)
        .unwrap_or_else(default_server_settings_json);
    if let Ok(mut guard) = state.settings_cache.write() {
        *guard = Some(loaded.clone());
    }
    loaded
}

pub fn save_settings(state: &AppState, settings: &Value) -> Result<(), RpcError> {
    if let Some(parent) = state.config.settings_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let prev_rev = std::fs::read_to_string(&state.config.settings_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .map(|raw| normalize_loaded_settings(raw).1)
        .unwrap_or(0);
    let envelope = json!({
        "migrationVersion": 3,
        "revision": prev_rev.saturating_add(1),
        "settings": settings,
    });
    let body = serde_json::to_string_pretty(&envelope).map_err(|e| RpcError::new(e.to_string()))?;
    let tmp_path = state.config.settings_path.with_extension("json.tmp");
    std::fs::write(&tmp_path, &body).map_err(|e| RpcError::new(e.to_string()))?;
    if std::fs::rename(&tmp_path, &state.config.settings_path).is_err() {
        std::fs::write(&state.config.settings_path, &body)
            .map_err(|e| RpcError::new(e.to_string()))?;
        let _ = std::fs::remove_file(&tmp_path);
    }
    if let Ok(mut guard) = state.settings_cache.write() {
        *guard = Some(settings.clone());
        state.keep_awake.settings_changed(settings);
    }
    if let Ok(mut guard) = state.provider_statuses_cache.write() {
        *guard = None;
    }
    Ok(())
}

pub fn cached_provider_statuses(state: &AppState, force_refresh: bool) -> Value {
    if !force_refresh {
        if let Some(val) = fresh_provider_statuses(state) {
            return val;
        }
    }
    let refresh_started = std::time::Instant::now();
    let _refresh = state
        .provider_statuses_refresh
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Another caller may have finished a probe while this one waited for the lock.
    if let Ok(guard) = state.provider_statuses_cache.read() {
        if let Some((at, ref val)) = *guard {
            let refreshed_while_waiting = at >= refresh_started;
            if refreshed_while_waiting || (!force_refresh && at.elapsed() < PROVIDER_STATUSES_TTL) {
                return val.clone();
            }
        }
    }
    let settings = load_settings(state);
    // JavaScript `toISOString()` form, as TypeScript `checkedAt`.
    let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let providers = serde_json::to_value(all_provider_statuses_with_instances(
        settings.get("providers").and_then(Value::as_object),
        settings.get("providerInstances").and_then(Value::as_object),
        &now,
    ))
    .unwrap_or_else(|_| Value::Array(Vec::new()));
    if let Ok(mut guard) = state.provider_statuses_cache.write() {
        *guard = Some((std::time::Instant::now(), providers.clone()));
    }
    providers
}

const PROVIDER_STATUSES_TTL: std::time::Duration = std::time::Duration::from_secs(60);

fn fresh_provider_statuses(state: &AppState) -> Option<Value> {
    let guard = state.provider_statuses_cache.read().ok()?;
    match *guard {
        Some((at, ref val)) if at.elapsed() < PROVIDER_STATUSES_TTL => Some(val.clone()),
        _ => None,
    }
}

/// Provider probes spawn CLIs; keep them off the async workers.
async fn provider_statuses_blocking(state: &AppState) -> Value {
    if let Some(val) = fresh_provider_statuses(state) {
        return val;
    }
    let state_c = state.clone();
    tokio::task::spawn_blocking(move || cached_provider_statuses(&state_c, false))
        .await
        .unwrap_or_else(|_| Value::Array(Vec::new()))
}

/// `build_config_payload` probes provider CLIs and editors on a cold cache.
async fn config_payload_blocking(state: &AppState) -> Value {
    let state_c = state.clone();
    match tokio::task::spawn_blocking(move || build_config_payload(&state_c)).await {
        Ok(payload) => payload,
        Err(_) => build_config_payload(state),
    }
}

/// Tells config subscribers the keybindings changed; clients refetch `server.getConfig`.
pub fn publish_keybindings_changed(state: &AppState, snapshot: &KeybindingsState) {
    // A keybinding edit has no provider changes. Provider snapshots and
    // providerStatuses own discovery, which can launch external CLIs.
    let _ = state.events.config.send(json!({
        "type": "configUpdated",
        "payload": { "issues": snapshot.issues_json(), "providers": [] },
    }));
}

fn keybindings_write_error(error: &KeybindingsWriteError) -> RpcError {
    RpcError::with_code(error.message(), error.code())
}

fn keybinding_result(
    state: &AppState,
    result: Result<KeybindingsState, KeybindingsWriteError>,
) -> RpcOutcome {
    match result {
        Ok(snapshot) => {
            publish_keybindings_changed(state, &snapshot);
            RpcOutcome::Unary(Ok(json!({
                "keybindings": snapshot.keybindings_json(),
                "issues": snapshot.issues_json(),
            })))
        }
        Err(error) => {
            // A stale edit means the file changed without the watcher noticing (or before it
            // did): publish what is on disk so every client catches up.
            if error.code() == "KEYBINDINGS_EDIT_STALE" {
                publish_keybindings_changed(state, &state.keybindings.snapshot());
            }
            RpcOutcome::Unary(Err(keybindings_write_error(&error)))
        }
    }
}

fn invalid_keybinding_input(detail: &str) -> RpcOutcome {
    RpcOutcome::Unary(Err(RpcError::with_code(
        format!("{KEYBINDING_INVALID_RULE_DETAIL}: {detail}"),
        "KEYBINDINGS_EDIT_INVALID",
    )))
}

fn deep_merge(base: &mut Value, patch: Value) {
    match (base, patch) {
        (Value::Object(b), Value::Object(p)) => {
            for (k, v) in p {
                if v.is_object() {
                    deep_merge(b.entry(k).or_insert_with(|| json!({})), v);
                } else {
                    b.insert(k, v);
                }
            }
        }
        (b, p) => *b = p,
    }
}

fn broadcast_settings(state: &AppState, settings: Value) -> Value {
    let view = redact_settings_for_client(settings);
    let _ = state.events.settings.send(json!({"settings":view}));
    let _ = state
        .events
        .config
        .send(json!({"type":"settingsUpdated","payload":{"settings":view}}));
    view
}

async fn refresh_provider_statuses(state: &Arc<AppState>) -> Result<Value, RpcError> {
    let shared = state.clone();
    let providers = tokio::task::spawn_blocking(move || cached_provider_statuses(&shared, true))
        .await
        .map_err(|e| RpcError::new(format!("Provider status refresh failed: {e}")))?;
    broadcast_provider_statuses(state, &providers);
    Ok(providers)
}

fn broadcast_provider_statuses(state: &AppState, providers: &Value) {
    let _ = state
        .events
        .provider_statuses
        .send(json!({ "providers": providers }));
    let _ = state.events.config.send(json!({
        "type": "providerStatuses",
        "payload": { "providers": providers },
    }));
}

fn read_current_rss_bytes() -> u64 {
    if let Some(bytes) = saint_providers::host_memory::current_process_rss_bytes() {
        return bytes;
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(statm) = std::fs::read_to_string("/proc/self/statm") {
            if let Some(rss_pages) = statm
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<u64>().ok())
            {
                return rss_pages.saturating_mul(4096);
            }
        }
    }
    0
}

pub(crate) mod mcp;

pub async fn handle(
    state: Arc<AppState>,
    method: &str,
    payload: Value,
    request_id: String,
    out_tx: mpsc::Sender<String>,
) -> RpcOutcome {
    match method {
        // --- Streaming subscriptions ---
        "server.subscribeConfig" => {
            let rx = state.events.config.subscribe();
            let initial = json!({
                "type": "snapshot",
                "config": config_payload_blocking(&state).await,
            });
            spawn_snapshot_broadcast_stream(initial, rx, request_id, out_tx)
        }
        "server.subscribeSettings" => {
            let rx = state.events.settings.subscribe();
            let initial = json!({ "settings": redact_settings_for_client(load_settings(&state)) });
            spawn_snapshot_broadcast_stream(initial, rx, request_id, out_tx)
        }
        "server.subscribeLifecycle" => {
            let rx = state.events.lifecycle.subscribe();
            let welcome = json!({
                "type": "welcome",
                "payload": {
                    "cwd": state.config.cwd.to_string_lossy(),
                    "homeDir": state.config.home_dir.to_string_lossy(),
                    "chatWorkspaceRoot": state.config.chat_workspace_root.to_string_lossy(),
                    "projectName": cwd_base_name(&state).unwrap_or_else(|| state.config.cwd.to_string_lossy().into_owned()),
                    "groupsWorkspaceRoot": state.config.groups_workspace_root.to_string_lossy(),
                    "studioWorkspaceRoot": state.config.studio_workspace_root.to_string_lossy(),
                }
            });
            let ready = json!({
                "type": "ready",
                "payload": {
                    "at": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                }
            });
            let handle = tokio::spawn(async move {
                if out_tx
                    .send(encode_chunk(&request_id, welcome))
                    .await
                    .is_err()
                {
                    return;
                }
                if out_tx.send(encode_chunk(&request_id, ready)).await.is_err() {
                    return;
                }
                let mut rx = rx;
                loop {
                    match rx.recv().await {
                        Ok(ev) => {
                            if out_tx.send(encode_chunk(&request_id, ev)).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
            RpcOutcome::Stream(handle)
        }
        "server.subscribeProviderStatuses" => {
            let rx = state.events.provider_statuses.subscribe();
            let initial = json!({ "providers": provider_statuses_blocking(&state).await });
            spawn_snapshot_broadcast_stream(initial, rx, request_id, out_tx)
        }
        "server.subscribeKeepAwake" => {
            let mut rx = state.keep_awake_status();
            RpcOutcome::Stream(tokio::spawn(async move {
                loop {
                    let item = rx.borrow_and_update().clone();
                    let chunk = crate::rpc_ws::encode_chunk(&request_id, item);
                    if out_tx.send(chunk).await.is_err() || rx.changed().await.is_err() {
                        break;
                    }
                }
            }))
        }
        "uiSync.subscribe" => {
            let rx = state.events.ui_sync.subscribe();
            let guard = state.ui_sync_state.lock().await;
            let presences: Vec<Value> = guard.presence.values().cloned().collect();
            let initial = json!({
                "type": "snapshot",
                "state": guard.state,
                "presences": presences,
            });
            drop(guard);
            spawn_snapshot_broadcast_stream(initial, rx, request_id, out_tx)
        }
        "device.subscribe" => {
            spawn_broadcast_stream(state.events.device.subscribe(), request_id, out_tx)
        }
        "computer.subscribe" => {
            spawn_broadcast_stream(state.events.computer.subscribe(), request_id, out_tx)
        }

        // --- Unary Server RPCs ---
        "server.getConfig" => RpcOutcome::Unary(Ok(config_payload_blocking(&state).await)),
        "server.getSettings" => {
            RpcOutcome::Unary(Ok(redact_settings_for_client(load_settings(&state))))
        }
        "server.updateSettings" => {
            let mut current = load_settings(&state);
            let providers_changed =
                payload.get("providers").is_some() || payload.get("providerInstances").is_some();
            let mut patch = payload;
            // Replace `providerInstances` wholesale (matching TS `applyServerSettingsPatch`)
            // so deleted instances or removed `enabled: false` overrides are never stuck.
            let replaced_instances = patch
                .as_object_mut()
                .and_then(|obj| obj.remove("providerInstances"));
            deep_merge(&mut current, patch);
            if let Some(mut next_instances) = replaced_instances {
                preserve_redacted_instance_secrets(&current, &mut next_instances);
                if let Some(obj) = current.as_object_mut() {
                    obj.insert("providerInstances".into(), next_instances);
                }
            }
            // Keep `serverPasswordConfigured` synchronized if opencode password was patched.
            if let Some(oc) = current
                .pointer_mut("/providers/opencode")
                .and_then(Value::as_object_mut)
            {
                if let Some(pw) = oc.get("serverPassword").and_then(Value::as_str) {
                    oc.insert(
                        "serverPasswordConfigured".into(),
                        json!(!pw.trim().is_empty()),
                    );
                }
            }
            match save_settings(&state, &current) {
                Ok(()) => {
                    if providers_changed {
                        state.provider_usage.invalidate_all().await;
                    }
                    let view = broadcast_settings(&state, current);
                    if providers_changed {
                        if let Err(err) = refresh_provider_statuses(&state).await {
                            tracing::warn!(error = %err.message,"Saved settings but failed to refresh provider statuses");
                        }
                    }
                    RpcOutcome::Unary(Ok(view))
                }
                Err(e) => RpcOutcome::Unary(Err(e)),
            }
        }
        "server.getRuntimeStatus" => {
            let mut status = crate::runtime_monitor::snapshot();
            status["runtime"] = json!("rust");
            status["uptimeMs"] = json!(state.started_at.elapsed().as_millis() as u64);
            RpcOutcome::Unary(Ok(status))
        }
        "server.getEnvironment" => {
            let os = match std::env::consts::OS {
                "macos" => "darwin",
                "linux" => "linux",
                "windows" => "windows",
                _ => "unknown",
            };
            let arch = match std::env::consts::ARCH {
                "aarch64" => "arm64",
                "x86_64" => "x64",
                _ => "other",
            };
            RpcOutcome::Unary(Ok(json!({
                "environmentId": state.config.server_instance_id,
                "label": server_environment_label(&state),
                "platform": { "os": os, "arch": arch },
                "serverVersion": state.config.server_build,
                "capabilities": { "repositoryIdentity": true },
            })))
        }
        "server.getDiagnostics" => {
            let (project_count, thread_count) = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok())
                .map(|db| {
                    (
                        db.list_projects().map(|v| v.len()).unwrap_or(0),
                        db.list_threads(None).map(|v| v.len()).unwrap_or(0),
                    )
                })
                .unwrap_or((0, 0));
            let children =
                crate::process_diagnostics::read_descendant_processes(std::process::id()).await;
            let child_rss: u64 = children.iter().map(|row| row.rss_bytes).sum();
            RpcOutcome::Unary(Ok(json!({
                "generatedAt": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                "process": {
                    "pid": std::process::id(),
                    "uptimeSeconds": state.started_at.elapsed().as_secs(),
                    "memory": {
                        "rssBytes": read_current_rss_bytes(),
                        "heapTotalBytes": 0,
                        "heapUsedBytes": 0,
                        "externalBytes": 0,
                        "arrayBuffersBytes": 0,
                    },
                },
                // TypeScript `MAX_DIAGNOSTIC_CHILD_PROCESSES`.
                "childProcesses": children
                    .iter()
                    .take(80)
                    .map(crate::process_diagnostics::ProcessRow::to_json)
                    .collect::<Vec<_>>(),
                "childProcessTotalCount": children.len(),
                "childProcessTotalRssBytes": child_rss,
                "projection": {
                    "projectCount": project_count,
                    "threadCount": thread_count,
                },
            })))
        }
        "server.refreshProviders" => {
            let providers = cached_provider_statuses(&state, true);
            broadcast_provider_statuses(&state, &providers);
            RpcOutcome::Unary(Ok(json!({ "providers": providers })))
        }
        "server.updateProvider" => {
            let provider = payload
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let mut settings = load_settings(&state);
            if let Some(enabled) = payload.get("enabled").and_then(Value::as_bool) {
                let Some(providers) = settings.get_mut("providers").and_then(Value::as_object_mut)
                else {
                    return RpcOutcome::Unary(Err(RpcError::new("Invalid provider settings.")));
                };
                let Some(entry) = providers
                    .entry(&provider)
                    .or_insert_with(|| json!({}))
                    .as_object_mut()
                else {
                    return RpcOutcome::Unary(Err(RpcError::new("Invalid provider settings.")));
                };
                entry.insert("enabled".into(), json!(enabled));
                if let Err(error) = save_settings(&state, &settings) {
                    return RpcOutcome::Unary(Err(error));
                }
                state.provider_usage.invalidate_provider(&provider).await;
                broadcast_settings(&state, settings);
                return RpcOutcome::Unary(
                    refresh_provider_statuses(&state)
                        .await
                        .map(|providers| json!({"providers":providers})),
                );
            }
            // Real provider CLI self-update path (when invoked without `enabled` toggle).
            let update_res = tokio::task::spawn_blocking({
                let prov = provider.clone();
                let settings_clone = settings.clone();
                move || -> Result<String, String> {
                    let custom_bin = settings_clone
                        .pointer(&format!("/providers/{prov}/binaryPath"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let (prog, args): (String, Vec<&str>) = match prov.as_str() {
                        "claudeAgent" => {
                            (custom_bin.unwrap_or("claude").to_string(), vec!["update"])
                        }
                        "antigravity" => (custom_bin.unwrap_or("agy").to_string(), vec!["update"]),
                        "codex" => (
                            "npm".to_string(),
                            vec!["install", "-g", "@openai/codex@latest"],
                        ),
                        "opencode" => (
                            custom_bin.unwrap_or("opencode").to_string(),
                            vec!["upgrade"],
                        ),
                        "cursor" => (
                            custom_bin.unwrap_or("cursor-agent").to_string(),
                            vec!["update"],
                        ),
                        "devin" => (custom_bin.unwrap_or("devin").to_string(), vec!["update"]),
                        "droid" => (custom_bin.unwrap_or("droid").to_string(), vec!["update"]),
                        "grok" => (
                            "npm".to_string(),
                            vec!["install", "-g", "@vibe-kit/grok-cli@latest"],
                        ),
                        other => {
                            return Err(format!(
                                "Automatic CLI update is not supported for provider '{other}'."
                            ));
                        }
                    };
                    let bin = saint_providers::generic_cli::resolve_binary_path(&prog)
                        .ok_or_else(|| format!("Executable '{prog}' not found on PATH."))?;
                    let mut cmd = {
                        #[cfg(windows)]
                        {
                            use std::os::windows::process::CommandExt;
                            let lower = bin.to_string_lossy().to_ascii_lowercase();
                            let mut c = if lower.ends_with(".cmd") || lower.ends_with(".bat") {
                                let mut s = std::process::Command::new("cmd");
                                s.args(["/C", &bin.to_string_lossy()]);
                                s
                            } else {
                                std::process::Command::new(&bin)
                            };
                            c.creation_flags(0x0800_0000);
                            c
                        }
                        #[cfg(not(windows))]
                        {
                            std::process::Command::new(&bin)
                        }
                    };
                    let out = cmd
                        .args(&args)
                        .stdin(std::process::Stdio::null())
                        .output()
                        .map_err(|e| format!("Failed to run update command: {e}"))?;
                    if out.status.success() {
                        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
                    } else {
                        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                        Err(if stderr.is_empty() {
                            format!("Provider update exited with status {:?}", out.status.code())
                        } else {
                            stderr
                        })
                    }
                }
            })
            .await
            .map_err(|e| RpcError::new(e.to_string()));

            match update_res {
                Ok(Ok(output)) => {
                    state.provider_usage.invalidate_provider(&provider).await;
                    let providers = cached_provider_statuses(&state, true);
                    broadcast_provider_statuses(&state, &providers);
                    RpcOutcome::Unary(Ok(json!({
                        "providers": providers,
                        "output": output,
                    })))
                }
                Ok(Err(detail)) => {
                    RpcOutcome::Unary(Err(RpcError::with_code(detail, "PROVIDER_UPDATE_FAILED")))
                }
                Err(e) => RpcOutcome::Unary(Err(e)),
            }
        }
        "server.upsertKeybinding" => {
            let rule = match payload.get("rule").map(decode_keybinding_rule) {
                Some(Ok(rule)) => rule,
                Some(Err(detail)) => return invalid_keybinding_input(&detail),
                None => return invalid_keybinding_input("\"rule\": missing"),
            };
            let replacing = match payload.get("replacing").map(decode_keybinding_rule) {
                None => None,
                Some(Ok(rule)) => Some(rule),
                Some(Err(detail)) => return invalid_keybinding_input(&detail),
            };
            let runtime = state.keybindings.clone();
            let result =
                tokio::task::spawn_blocking(move || runtime.upsert(&rule, replacing.as_ref()))
                    .await
                    .unwrap_or_else(|error| {
                        Err(KeybindingsWriteError::Config {
                            path: state.config.keybindings_path.to_string_lossy().into_owned(),
                            detail: format!("keybindings write task failed ({error})"),
                        })
                    });
            keybinding_result(&state, result)
        }
        "server.editKeybindings" => {
            let edits: Vec<KeybindingEdit> = match payload
                .get("edits")
                .cloned()
                .map(serde_json::from_value::<Vec<KeybindingEdit>>)
            {
                Some(Ok(edits)) => edits,
                Some(Err(error)) => {
                    return invalid_keybinding_input(&format!("\"edits\": {error}"));
                }
                None => return invalid_keybinding_input("\"edits\": missing"),
            };
            let runtime = state.keybindings.clone();
            let result = tokio::task::spawn_blocking(move || runtime.edit(&edits))
                .await
                .unwrap_or_else(|error| {
                    Err(KeybindingsWriteError::Config {
                        path: state.config.keybindings_path.to_string_lossy().into_owned(),
                        detail: format!("keybindings write task failed ({error})"),
                    })
                });
            keybinding_result(&state, result)
        }
        "server.listExternalMcpIntegrations" => {
            let res = (|| {
                let db = state
                    .db
                    .as_ref()
                    .ok_or_else(|| RpcError::new("Database unavailable"))?;
                let records = db
                    .lock()
                    .unwrap()
                    .list_external_mcp_integration_records()
                    .map_err(|e| RpcError::new(e.to_string()))?;
                let items: Vec<Value> = records
                    .iter()
                    .map(|rec| format_external_mcp_integration(&state, rec))
                    .collect::<Result<_, _>>()?;
                Ok(Value::Array(items))
            })();
            RpcOutcome::Unary(res)
        }
        "server.createExternalMcpIntegration" => {
            RpcOutcome::Unary(handle_create_external_mcp_integration(&state, &payload))
        }
        "server.revokeExternalMcpIntegration" => {
            let res = (|| {
                let integration_id = payload
                    .get("integrationId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        RpcError::with_code("integrationId is required", "INVALID_INPUT")
                    })?;
                let db = state
                    .db
                    .as_ref()
                    .ok_or_else(|| RpcError::new("Database unavailable"))?;
                let revoked = db
                    .lock()
                    .unwrap()
                    .revoke_external_mcp_integration(integration_id)
                    .map_err(|e| RpcError::new(e.to_string()))?;
                Ok(json!({ "revoked": revoked }))
            })();
            RpcOutcome::Unary(res)
        }
        "server.refreshExternalMcpPairing" => {
            RpcOutcome::Unary(handle_refresh_external_mcp_pairing(&state, &payload))
        }
        "server.listMcpConnectors" | "server.getMcpConnectorSetup"
        | "server.connectMcpConnector" | "server.disconnectMcpConnector"
            if !mcp::available(&state) =>
        {
            RpcOutcome::Unary(Err(RpcError::new(
                "Connectors can be managed only on the computer running Saint.",
            )))
        }
        "server.listMcpConnectors" => {
            let path = state
                .config
                .state_dir
                .join("secrets")
                .join("mcp-connectors.bin");
            let bytes = match tokio::fs::read(path).await {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(_) => {
                    return RpcOutcome::Unary(Err(RpcError::new("Cannot read saved connectors.")))
                }
            };
            RpcOutcome::Unary(mcp_connector_list(&bytes))
        }
        "server.getMcpConnectorSetup" => {
            RpcOutcome::Unary(Ok(json!({
                "redirectUrl": mcp::oauth::redirect(&state),
            })))
        }
        "server.connectMcpConnector" | "server.disconnectMcpConnector" => RpcOutcome::Unary(
            mcp::change(&state, method, &payload).await,
        ),
        "server.listWorktrees" => {
            let dir = state.config.worktrees_dir.clone();
            let res = tokio::task::spawn_blocking(move || list_managed_worktrees(&dir))
                .await
                .map_err(|e| RpcError::new(format!("Failed to list managed worktrees: {e}")))
                .and_then(|r| {
                    r.map_err(|e| RpcError::new(format!("Failed to list managed worktrees: {e}")))
                })
                .map(|worktrees| json!({ "worktrees": worktrees }));
            RpcOutcome::Unary(res)
        }
        "server.listLocalServers" => {
            let mut guard = state.dev_servers.lock().await;
            let mut dead = Vec::new();
            let mut servers = Vec::new();
            for (id, proc_entry) in guard.iter_mut() {
                if let Ok(Some(_)) = proc_entry.child.try_wait() {
                    dead.push(id.clone());
                    continue;
                }
                let Some(pid) = proc_entry.child.id().filter(|p| *p > 0) else {
                    continue;
                };
                servers.push(json!({
                    "id": proc_entry.id,
                    "pid": pid,
                    "command": proc_entry.command,
                    "displayName": proc_entry.name,
                    "cwd": proc_entry.cwd,
                    "args": "",
                    "ports": [],
                    "addresses": [],
                    "isStoppable": true,
                }));
            }
            for id in dead {
                guard.remove(&id);
            }
            RpcOutcome::Unary(Ok(json!({
                "generatedAt": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                "servers": servers,
            })))
        }
        "server.stopLocalServer" => {
            let pid_target = payload.get("pid").and_then(Value::as_u64).map(|p| p as u32);
            let id_target = payload.get("id").and_then(Value::as_str);
            let mut guard = state.dev_servers.lock().await;
            let matched_key = guard.iter().find_map(|(k, v)| {
                if (pid_target.is_some() && v.child.id() == pid_target)
                    || id_target == Some(k.as_str())
                {
                    Some(k.clone())
                } else {
                    None
                }
            });
            if let Some(key) = matched_key {
                if let Some(entry) = guard.get_mut(&key) {
                    let pid = entry.child.id().unwrap_or(pid_target.unwrap_or(1));
                    if let Err(error) = entry.stop().await {
                        return RpcOutcome::Unary(Err(error));
                    }
                    guard.remove(&key);
                    RpcOutcome::Unary(Ok(json!({
                        "pid": pid.max(1),
                        "stopped": true,
                    })))
                } else {
                    RpcOutcome::Unary(Ok(json!({
                        "pid": pid_target.unwrap_or(1).max(1),
                        "stopped": false,
                    })))
                }
            } else {
                RpcOutcome::Unary(Ok(json!({
                    "pid": pid_target.unwrap_or(1).max(1),
                    "stopped": false,
                    "message": "No matching managed local server process found.",
                })))
            }
        }
        "server.getProviderUsageSnapshot" => {
            let provider = payload
                .get("provider")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let home_path = payload
                .get("homePath")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let snap = crate::provider_usage::get_provider_usage_snapshot(
                state.clone(),
                provider,
                home_path,
            )
            .await;
            RpcOutcome::Unary(Ok(snap.unwrap_or(Value::Null)))
        }
        "server.listProviderUsage" => {
            let force_refresh = payload
                .get("forceRefresh")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let provider = payload
                .get("provider")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let list =
                crate::provider_usage::list_provider_usage(state.clone(), force_refresh, provider)
                    .await;
            RpcOutcome::Unary(Ok(Value::Array(list)))
        }
        "server.readThreadDiagnostics" => {
            let res = (|| {
                let source = payload
                    .get("source")
                    .and_then(Value::as_str)
                    .unwrap_or("events");
                let thread_id = payload
                    .get("threadId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| RpcError::with_code("threadId is required", "INVALID_INPUT"))?;
                let before_seq = payload
                    .get("cursor")
                    .and_then(Value::as_str)
                    .and_then(|s| s.trim().parse::<i64>().ok());
                let limit = payload
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(50)
                    .clamp(1, 200) as usize;
                let event_types: Option<Vec<String>> = payload
                    .get("eventTypes")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(ToString::to_string)
                            .collect()
                    });
                let turn_id = payload.get("turnId").and_then(Value::as_str);
                let payload_mode = payload.get("payloadMode").and_then(Value::as_str);
                let include_details = payload.get("includeDetails").and_then(Value::as_bool);
                // Options of the other source are refused, as in the TS owner reader.
                if (source == "events" && (turn_id.is_some() || include_details.is_some()))
                    || (source == "runtime" && payload_mode.is_some())
                {
                    return Err(RpcError::with_code(
                        "Diagnostic options do not match the requested source.",
                        "INVALID_INPUT",
                    ));
                }
                let payload_mode = payload_mode.unwrap_or("summary");
                if !matches!(payload_mode, "none" | "summary" | "full") {
                    return Err(RpcError::with_code(
                        "payloadMode must be \"none\", \"summary\", or \"full\".",
                        "INVALID_INPUT",
                    ));
                }
                let detailed = payload_mode == "full" || include_details == Some(true);
                let applied_limit = if detailed {
                    limit.min(crate::thread_diagnostics::DETAILED_PAGE_LIMIT)
                } else {
                    limit
                };
                let db = state
                    .db
                    .as_ref()
                    .ok_or_else(|| RpcError::new("Database unavailable"))?;
                let guard = db.lock().unwrap();
                let mut page = match source {
                    "runtime" => guard
                        .read_thread_runtime_diagnostics(
                            thread_id,
                            before_seq,
                            applied_limit,
                            event_types.as_deref(),
                            turn_id,
                        )
                        .map_err(|e| RpcError::new(e.to_string()))?,
                    // Raw payloads are read once and shaped here: summary by default, the
                    // diagnostic sanitizer for `full`.
                    "events" => guard
                        .read_thread_orchestration_diagnostics(
                            thread_id,
                            before_seq,
                            applied_limit,
                            event_types.as_deref(),
                            "full",
                        )
                        .map_err(|e| RpcError::new(e.to_string()))?,
                    other => {
                        return Err(RpcError::with_code(
                            format!("Invalid diagnostics source: {other}"),
                            "INVALID_INPUT",
                        ));
                    }
                };
                drop(guard);
                let rows = page["events"].as_array().cloned().unwrap_or_default();
                page["events"] = Value::Array(if source == "runtime" {
                    crate::thread_diagnostics::shape_runtime_events(
                        &rows,
                        include_details == Some(true),
                    )
                } else {
                    crate::thread_diagnostics::shape_events(&rows, payload_mode)
                });
                if let Some(obj) = page.as_object_mut() {
                    obj.remove("requestedLimit");
                    obj.remove("appliedLimit");
                    if applied_limit != limit {
                        obj.insert("requestedLimit".into(), json!(limit));
                        obj.insert("appliedLimit".into(), json!(applied_limit));
                    }
                }
                Ok(page)
            })();
            RpcOutcome::Unary(res)
        }
        "server.prewarmVoice" => RpcOutcome::Unary(match voice_codex_target(&state, &payload) {
            Ok(target) => crate::voice_transcription::prewarm_voice(&target).await,
            Err(error) => Err(error),
        }),
        "server.transcribeVoice" => RpcOutcome::Unary(
            async {
                // TS admits the upload before resolving the instance, so a full
                // gate fails fast without touching Codex.
                let _permit = crate::voice_transcription::acquire_upload_permit()?;
                let target = voice_codex_target(&state, &payload)?;
                let clip = crate::voice_transcription::parse_clip_input(&payload)?;
                crate::voice_transcription::transcribe_voice(&target, &clip).await
            }
            .await,
        ),
        "server.consumeCodexResetCredit" => {
            let account_id = payload
                .get("accountId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let idempotency_key = payload
                .get("idempotencyKey")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let credit_id = payload
                .get("creditId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match (account_id, idempotency_key) {
                (Some(aid), Some(ikey)) => RpcOutcome::Unary(
                    crate::provider_usage::consume_codex_reset_credit(&state, aid, ikey, credit_id)
                        .await,
                ),
                _ => RpcOutcome::Unary(Err(RpcError::with_code(
                    "accountId and idempotencyKey are required",
                    "INVALID_INPUT",
                ))),
            }
        }
        "server.generateAutomationIntent" | "server.generateThreadRecap" => {
            RpcOutcome::Unary(super::text_generation::generate(&state, method, &payload).await)
        }

        // --- Provider RPCs ---
        "provider.listModels" => {
            let requested = payload
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("");
            let requested_instance = payload
                .get("instanceId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if requested == "codex" {
                let instance = requested_instance.unwrap_or("codex");
                let settings = load_settings(&state);
                let home = match codex_home(&settings, instance) {
                    Ok(home) => home,
                    Err(error) => return RpcOutcome::Unary(Err(RpcError::new(error))),
                };
                let Some((bin, _)) =
                    super::orchestration::resolve_configured_binary(&state, "codex", instance)
                else {
                    return RpcOutcome::Unary(Err(RpcError::new(
                        "Codex CLI is not installed on this host.",
                    )));
                };
                let result = crate::provider_runtime::query_codex_catalog_or_limits(
                    &bin,
                    home.as_deref(),
                    "model/list",
                )
                .await;
                let Some(rows) = result.as_ref().and_then(Value::as_array) else {
                    return RpcOutcome::Unary(Err(RpcError::new(
                        "Codex app-server model/list failed or timed out.",
                    )));
                };
                return RpcOutcome::Unary(Ok(json!({
                    "models": codex_models(rows), "source": "codex-app-server", "cached": false,
                })));
            }
            if requested == "claudeAgent" {
                let instance = requested_instance.unwrap_or("claudeAgent");
                if !provider_instance_enabled(&load_settings(&state), requested, instance) {
                    return RpcOutcome::Unary(Ok(unavailable_list("models", "disabled")));
                }
                return RpcOutcome::Unary(
                    handle_list_claude_models(&state, &payload, instance).await,
                );
            }
            let force = payload
                .get("refresh")
                .map(|v| v.as_str() == Some("now") || v.as_bool() == Some(true))
                .unwrap_or(false);
            let state_c = state.clone();
            let statuses =
                tokio::task::spawn_blocking(move || cached_provider_statuses(&state_c, force))
                    .await
                    .unwrap_or_else(|_| Value::Array(Vec::new()));
            let found = statuses.as_array().and_then(|arr| {
                if let Some(inst) = requested_instance {
                    if let Some(m) = arr.iter().find(|s| s["instanceId"].as_str() == Some(inst)) {
                        return Some(m);
                    }
                }
                arr.iter()
                    .find(|s| s["provider"].as_str() == Some(requested))
            });
            let canonical_source = match requested {
                "antigravity" => "antigravity.cli",
                "cursor" => "cursor.cli",
                "droid" => "droid-acp",
                "opencode" => "opencode-cli",
                "pi" => "pi.sdk",
                "devin" => "devin-cli",
                "omp" => "omp-cli",
                _ => "static",
            };
            match found {
                Some(st) => RpcOutcome::Unary(Ok(json!({
                    "models": st["models"],
                    "source": canonical_source,
                    "cached": !force,
                }))),
                None => {
                    if let Ok(kind) =
                        serde_json::from_value::<saint_contracts::ProviderKind>(json!(requested))
                    {
                        let models = serde_json::to_value(default_models_for_provider(kind))
                            .unwrap_or_else(|_| json!([]));
                        RpcOutcome::Unary(Ok(json!({
                            "models": models,
                            "source": canonical_source,
                            "cached": true,
                        })))
                    } else {
                        RpcOutcome::Unary(Err(RpcError::new(format!(
                            "Unknown provider: {requested}"
                        ))))
                    }
                }
            }
        }
        "provider.listSkills" => {
            RpcOutcome::Unary(handle_list_skills(&state, &payload, false).await)
        }
        "provider.listSkillsCatalog" => {
            RpcOutcome::Unary(handle_list_skills(&state, &payload, true).await)
        }
        "provider.listCommands" => RpcOutcome::Unary(handle_list_commands(&state, &payload).await),
        "provider.listAgents" => RpcOutcome::Unary(handle_list_agents(&state, &payload).await),
        "provider.listPlugins" => RpcOutcome::Unary(handle_list_plugins(&state, &payload)),
        "provider.readPlugin" => RpcOutcome::Unary(handle_read_plugin(&state, &payload)),
        "provider.getComposerCapabilities" => {
            let (provider, instance) = discovery_target(&payload);
            let enabled = provider_instance_enabled(&load_settings(&state), &provider, &instance);
            RpcOutcome::Unary(Ok(composer_capabilities(&provider, enabled)))
        }
        // Each Rust turn runs its own provider process, so no live session exists between
        // turns: report `live: false` (the context monitor then ignores the live view), but list
        // what is really configured for the thread's workspace instead of an empty shell.
        "provider.getContextUsage" => {
            RpcOutcome::Unary(thread_workspace(&state, &payload).map(|cwd| {
                let memory_files: Vec<Value> = ["AGENTS.md", "CLAUDE.md"]
                    .iter()
                    .filter_map(|name| {
                        let path = cwd.join(name);
                        let meta = std::fs::metadata(&path).ok()?;
                        Some(json!({
                            "path": path.to_string_lossy(),
                            "type": "Project",
                            "tokens": meta.len() / 4,
                        }))
                    })
                    .collect();
                json!({
                    "supported": !memory_files.is_empty(),
                    "live": false,
                    "categories": Vec::<Value>::new(),
                    "mcpTools": Vec::<Value>::new(),
                    "deferredBuiltinTools": Vec::<Value>::new(),
                    "systemTools": Vec::<Value>::new(),
                    "systemPromptSections": Vec::<Value>::new(),
                    "memoryFiles": memory_files,
                    "agents": Vec::<Value>::new(),
                })
            }))
        }
        // Servers configured for the thread's workspace, with the contract's `configured` state:
        // no live provider session reports connection status between turns.
        "provider.getMcpStatus" => {
            RpcOutcome::Unary(thread_workspace(&state, &payload).map(|cwd| {
                let servers = discover_mcp_servers(&state.config.home_dir, &cwd);
                json!({
                    "supported": !servers.is_empty(),
                    "live": false,
                    "servers": servers,
                })
            }))
        }
        "provider.compactThread" => RpcOutcome::Unary(
            super::project_import::compact_thread(
                &state,
                payload["threadId"].as_str().unwrap_or_default(),
            )
            .await,
        ),

        // --- Stats / Studio / Economy ---
        "stats.getProfileStats" => {
            let utc_offset_minutes = payload
                .get("utcOffsetMinutes")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            RpcOutcome::Unary(Ok(build_profile_stats(&state, utc_offset_minutes).await))
        }
        "stats.getProfileTokenStats" => {
            let utc_offset_minutes = payload
                .get("utcOffsetMinutes")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            RpcOutcome::Unary(build_profile_token_stats(&state, utc_offset_minutes))
        }
        "stats.getProviderContributions" => {
            let provider = payload
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("codex")
                .to_string();
            let utc_offset_minutes = payload
                .get("utcOffsetMinutes")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            RpcOutcome::Unary(Ok(build_provider_contributions(
                &state,
                &provider,
                utc_offset_minutes,
            )))
        }
        "stats.getRecap" => {
            let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            let from = payload
                .get("from")
                .and_then(Value::as_str)
                .unwrap_or(&now)
                .to_string();
            let to = payload
                .get("to")
                .and_then(Value::as_str)
                .unwrap_or(&now)
                .to_string();
            let boundaries: Vec<String> = payload
                .get("slotBoundaries")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            RpcOutcome::Unary(build_recap(&state, &from, &to, &boundaries))
        }
        "studio.listThreadOutputs" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let mut entries = Vec::new();
            let root = &state.config.studio_workspace_root;
            let dir = if thread_id.is_empty() {
                root.clone()
            } else {
                root.join(thread_id)
            };
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for entry in rd.flatten().take(200) {
                    if let Ok(meta) = entry.metadata() {
                        if meta.is_file() {
                            let full_path = entry.path();
                            let rel = full_path
                                .strip_prefix(root)
                                .unwrap_or(&full_path)
                                .to_string_lossy()
                                .replace('\\', "/");
                            let modified_at = meta
                                .modified()
                                .ok()
                                .map(chrono::DateTime::<Utc>::from)
                                .unwrap_or_else(Utc::now)
                                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                            entries.push(json!({
                                "name": entry.file_name().to_string_lossy(),
                                "relativePath": rel,
                                "fullPath": full_path.to_string_lossy(),
                                "modifiedAt": modified_at,
                            }));
                        }
                    }
                }
            }
            RpcOutcome::Unary(Ok(json!({ "entries": entries })))
        }
        "economy.status" => RpcOutcome::Unary(build_economy_status(&state).await),
        "economy.update" => {
            let mut settings_val = load_settings(&state);
            let mut eco = settings_val
                .get("economy")
                .cloned()
                .unwrap_or_else(default_economy_settings);
            deep_merge(&mut eco, payload);
            if eco["warnUsedPct"].as_f64().unwrap_or(85.0)
                > eco["criticalUsedPct"].as_f64().unwrap_or(95.0)
            {
                return RpcOutcome::Unary(Err(RpcError::exception(
                    "EconomyError",
                    "The warn threshold must not exceed critical.",
                )));
            }
            if let Some(obj) = settings_val.as_object_mut() {
                obj.insert("economy".to_string(), eco);
            }
            if let Err(e) = save_settings(&state, &settings_val) {
                return RpcOutcome::Unary(Err(e));
            }
            RpcOutcome::Unary(build_economy_status(&state).await)
        }
        "economy.agent" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
            if action == "hibernate" {
                if state.turn_runtime.has_active_turn(thread_id).await
                    || state.turn_runtime.has_queued_turns(thread_id).await
                    || state.active_turn_cancels.lock().await.contains_key(thread_id)
                {
                    return RpcOutcome::Unary(Err(RpcError::exception(
                        "EconomyError",
                        "The agent is busy; try again.",
                    )));
                }
            } else if action != "wake" {
                return RpcOutcome::Unary(Err(RpcError::new("Unknown economy action.")));
            }
            let changed = state.db.as_ref().and_then(|db| db.lock().ok()).map(|db| {
                db.set_session_hibernated(thread_id, action == "hibernate", &Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
            });
            match changed {
                Some(Ok(false)) if action == "hibernate" => {
                    return RpcOutcome::Unary(Err(RpcError::exception(
                        "EconomyError",
                        "The agent has no live session.",
                    )));
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => return RpcOutcome::Unary(Err(RpcError::new(e.to_string()))),
                None => return RpcOutcome::Unary(Err(RpcError::new("Session database unavailable."))),
            }
            RpcOutcome::Unary(build_economy_status(&state).await)
        }

        // --- Editor / UI Sync / Device / Computer ---
        "editor.intelligence" => RpcOutcome::Unary(state.editor.request(payload).await),
        "editor.debug.start" => RpcOutcome::Unary(state.editor_debug.start(payload).await),
        "editor.debug.action" => RpcOutcome::Unary(state.editor_debug.action(payload).await),
        "editor.debug.poll" => RpcOutcome::Unary(state.editor_debug.poll(payload).await),
        "uiSync.getSnapshot" | "uiSync.seed" => {
            let guard = state.ui_sync_state.lock().await;
            let presences: Vec<Value> = guard.presence.values().cloned().collect();
            RpcOutcome::Unary(Ok(json!({
                "state": guard.state,
                "presences": presences,
            })))
        }
        "uiSync.seedIfEmpty" => {
            let mut guard = state.ui_sync_state.lock().await;
            if !guard.seeded {
                let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                guard.seeded = true;
                guard.revision += 1;
                let rev = guard.revision;
                guard.updated_at = now.clone();
                if let Some(obj) = guard.state.as_object_mut() {
                    obj.insert("seeded".into(), json!(true));
                    obj.insert("revision".into(), json!(rev));
                    obj.insert("updatedAt".into(), json!(now));
                    for key in ["projects", "threads", "sidebar", "appearance", "drafts"] {
                        if let Some(v) = payload.get(key) {
                            obj.insert(key.into(), v.clone());
                        }
                    }
                }
                persist_ui_sync_state(&state, &guard.state);
                let presences: Vec<Value> = guard.presence.values().cloned().collect();
                let snapshot_event = json!({
                    "type": "snapshot",
                    "state": guard.state,
                    "presences": presences,
                });
                let _ = state.events.ui_sync.send(snapshot_event);
            }
            let presences: Vec<Value> = guard.presence.values().cloned().collect();
            RpcOutcome::Unary(Ok(json!({
                "state": guard.state,
                "presences": presences,
            })))
        }
        "uiSync.applyOps" => {
            let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            let client_id = payload
                .get("clientId")
                .and_then(Value::as_str)
                .unwrap_or("default")
                .to_string();
            let ops = payload
                .get("ops")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut guard = state.ui_sync_state.lock().await;
            if ops.is_empty() {
                return RpcOutcome::Unary(Ok(json!({
                    "revision": guard.revision,
                    "updatedAt": guard.updated_at,
                })));
            }
            for op in &ops {
                apply_ui_sync_op(&mut guard.state, op, &client_id);
            }
            guard.ops.extend(ops.iter().cloned());
            if guard.ops.len() > 500 {
                let drain = guard.ops.len() - 500;
                guard.ops.drain(..drain);
            }
            guard.seeded = true;
            guard.revision += 1;
            let revision = guard.revision;
            guard.updated_at = now.clone();
            if let Some(obj) = guard.state.as_object_mut() {
                obj.insert("seeded".into(), json!(true));
                obj.insert("revision".into(), json!(revision));
                obj.insert("updatedAt".into(), json!(now));
            }
            persist_ui_sync_state(&state, &guard.state);
            drop(guard);
            let _ = state.events.ui_sync.send(json!({
                "type": "opsApplied",
                "revision": revision,
                "updatedAt": now,
                "originClientId": client_id,
                "ops": ops,
            }));
            RpcOutcome::Unary(Ok(json!({
                "revision": revision,
                "updatedAt": now,
            })))
        }
        "uiSync.updatePresence" => {
            let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            let client_id = payload
                .get("clientId")
                .and_then(Value::as_str)
                .unwrap_or("default")
                .to_string();
            let entry = json!({
                "clientId": client_id,
                "deviceLabel": payload
                    .get("deviceLabel")
                    .or_else(|| payload.get("label"))
                    .and_then(Value::as_str)
                    .unwrap_or("Unknown"),
                "deviceType": payload
                    .get("deviceType")
                    .and_then(Value::as_str)
                    .unwrap_or("desktop"),
                "isPwa": payload
                    .get("isPwa")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                "activeThreadId": payload.get("activeThreadId").and_then(Value::as_str),
                "activeRoute": payload
                    .get("activeRoute")
                    .and_then(Value::as_str)
                    .unwrap_or("/"),
                "typingInThreadId": payload.get("typingInThreadId").and_then(Value::as_str),
                "updatedAt": now,
            });
            let mut guard = state.ui_sync_state.lock().await;
            let cutoff = (Utc::now() - chrono::Duration::seconds(90))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            guard.presence.retain(|_, v| {
                v.get("updatedAt")
                    .and_then(Value::as_str)
                    .is_some_and(|ts| ts >= cutoff.as_str())
            });
            guard.presence.insert(client_id, entry);
            let presences: Vec<Value> = guard.presence.values().cloned().collect();
            drop(guard);
            let _ = state.events.ui_sync.send(json!({
                "type": "presenceUpdated",
                "presences": presences,
            }));
            RpcOutcome::Unary(Ok(Value::Null))
        }
        "device.getThreadState" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match thread_id {
                Some(tid) => RpcOutcome::Unary(Ok(json!({
                    "threadId": tid,
                    "version": 0,
                    "attachedDeviceUdid": Value::Null,
                    "devices": [],
                    "agentActive": false,
                    "availability": device_availability(),
                    "lastError": Value::Null,
                }))),
                None => RpcOutcome::Unary(Err(RpcError::with_code(
                    "threadId is required",
                    "INVALID_INPUT",
                ))),
            }
        }
        "computer.getStatus" => RpcOutcome::Unary(Ok(computer_status_snapshot(&state, method).await)),
        "computer.getThreadState" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match thread_id {
                Some(tid) => {
                    let mut status = computer_status_snapshot(&state, method).await;
                    RpcOutcome::Unary(Ok(json!({
                        "threadId": tid,
                        "version": 0,
                        "computerId": status["computerId"],
                        "windows": status["windows"].take(),
                        "screenSize": status["screenSize"].take(),
                        "agentActive": false,
                        "controlledByOtherThread": false,
                        "availability": status["availability"],
                        "health": status["health"],
                        "capabilities": status["capabilities"],
                        "inputStopped": status["inputStopped"],
                        "lastError": Value::Null,
                    })))
                }
                None => RpcOutcome::Unary(Err(RpcError::with_code(
                    "threadId is required",
                    "INVALID_INPUT",
                ))),
            }
        }
        "computer.getAuditHistory" => RpcOutcome::Unary(
            super::computer_audit::read(&state.config.state_dir, &payload).await,
        ),
        "computer.getScreenSize"
        | "computer.getState"
        | "computer.listWindows"
        | "device.list"
        | "device.screenshot"
        | "device.describeUi" => {
            RpcOutcome::Unary(super::observation::observe(&state, method, &payload).await)
        }
        m if COMPUTER_CONTROL_METHODS.contains(&m) => RpcOutcome::Unary(Err(RpcError::with_code(
            COMPUTER_CONTROL_UNSUPPORTED,
            "UNSUPPORTED",
        ))),
        m if DEVICE_CONTROL_METHODS.contains(&m) => RpcOutcome::Unary(Err(RpcError::with_code(
            DEVICE_CONTROL_UNSUPPORTED,
            "UNSUPPORTED",
        ))),
        "device.status" | "computer.status" => RpcOutcome::Unary(Ok(json!({
            "platform": node_platform(),
            "arch": std::env::consts::ARCH,
            "available": cfg!(any(target_os = "macos", target_os = "linux", target_os = "windows")),
        }))),
        other => RpcOutcome::Unary(Err(RpcError::with_code(
            format!("Method not implemented: {other}"),
            "METHOD_NOT_FOUND",
        ))),
    }
}

pub fn build_config_payload(state: &AppState) -> Value {
    let providers = cached_provider_statuses(state, false);
    let editors = state.editors_cache.get_or_init(detect_editors);
    let keybindings = state.keybindings.snapshot();
    json!({
        "cwd": state.config.cwd.to_string_lossy(),
        "homeDir": state.config.home_dir.to_string_lossy(),
        "chatWorkspaceRoot": state.config.chat_workspace_root.to_string_lossy(),
        "worktreesDir": state.config.worktrees_dir.to_string_lossy(),
        "keybindingsConfigPath": state.config.keybindings_path.to_string_lossy(),
        "keybindings": keybindings.keybindings_json(),
        "defaultKeybindings": serde_json::to_value(default_resolved_keybindings()).unwrap_or_else(|_| json!([])),
        "issues": keybindings.issues_json(),
        "providers": providers,
        "availableEditors": editors,
        "groupsWorkspaceRoot": state.config.groups_workspace_root.to_string_lossy(),
        "studioWorkspaceRoot": state.config.studio_workspace_root.to_string_lossy(),
    })
}

fn detect_editors() -> Vec<String> {
    let candidates: &[(&str, &[&str], &[&str])] = &[
        ("cursor", &["cursor"], &["Cursor"]),
        ("trae", &["trae"], &["Trae"]),
        ("vscode", &["code"], &["Visual Studio Code"]),
        (
            "vscode-insiders",
            &["code-insiders"],
            &["Visual Studio Code - Insiders"],
        ),
        ("vscodium", &["codium"], &["VSCodium"]),
        ("zed", &["zed", "zeditor"], &["Zed"]),
        ("windsurf", &["windsurf"], &["Windsurf"]),
        ("sublime", &["subl"], &["Sublime Text"]),
        ("antigravity", &["agy"], &["Antigravity"]),
        ("ghostty", &["ghostty"], &["Ghostty"]),
        ("muxy", &["muxy"], &["Muxy"]),
        (
            "terminal",
            &[
                "wt",
                "gnome-terminal",
                "kgx",
                "konsole",
                "xfce4-terminal",
                "tilix",
                "terminator",
                "x-terminal-emulator",
                "kitty",
                "alacritty",
                "wezterm",
                "pwsh",
            ],
            &["Terminal"],
        ),
        ("iterm", &["iterm2"], &["iTerm"]),
        ("warp", &["warp"], &["Warp"]),
        ("xcode", &["xed"], &["Xcode"]),
        (
            "idea",
            &["idea", "idea64", "idea.sh", "intellij-idea"],
            &[
                "IntelliJ IDEA",
                "IntelliJ IDEA Ultimate",
                "IntelliJ IDEA Community Edition",
                "IntelliJ IDEA CE",
            ],
        ),
        (
            "webstorm",
            &["webstorm", "wstorm", "webstorm64", "webstorm.sh"],
            &["WebStorm"],
        ),
        (
            "pycharm",
            &[
                "pycharm",
                "charm",
                "pycharm64",
                "pycharm.sh",
                "pycharm-professional",
            ],
            &["PyCharm", "PyCharm Professional", "PyCharm CE"],
        ),
        (
            "phpstorm",
            &["phpstorm", "pstorm", "phpstorm64", "phpstorm.sh"],
            &["PhpStorm"],
        ),
        ("goland", &["goland", "goland64", "goland.sh"], &["GoLand"]),
        ("clion", &["clion", "clion64", "clion.sh"], &["CLion"]),
        ("rider", &["rider", "rider64", "rider.sh"], &["Rider"]),
        (
            "rubymine",
            &["rubymine", "mine", "rubymine64", "rubymine.sh"],
            &["RubyMine"],
        ),
        (
            "datagrip",
            &["datagrip", "datagrip64", "datagrip.sh"],
            &["DataGrip"],
        ),
        (
            "rustrover",
            &["rustrover", "rustrover64", "rustrover.sh"],
            &["RustRover"],
        ),
        (
            "android-studio",
            &["studio", "android-studio", "studio.sh"],
            &["Android Studio"],
        ),
    ];

    let mut found: Vec<String> = candidates
        .iter()
        .filter(|(_, cmds, mac_apps)| {
            let cli_ok = cmds
                .iter()
                .any(|bin| saint_providers::generic_cli::find_binary_on_path(bin));
            if cli_ok {
                return true;
            }
            #[cfg(target_os = "macos")]
            {
                let home = std::env::var("HOME").ok();
                return mac_apps.iter().any(|app| {
                    Path::new("/Applications")
                        .join(format!("{app}.app"))
                        .exists()
                        || home.as_deref().is_some_and(|h| {
                            Path::new(h)
                                .join("Applications")
                                .join(format!("{app}.app"))
                                .exists()
                        })
                });
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = mac_apps;
                false
            }
        })
        .map(|(id, _, _)| (*id).to_string())
        .collect();
    found.push("file-manager".to_string());
    found
}

fn persist_ui_sync_state(state: &AppState, ui_state: &Value) {
    let path = state.config.state_dir.join("ui-sync-state.json");
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(body) = serde_json::to_string_pretty(ui_state) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, &body).is_ok() && std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::write(&path, &body);
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

fn toggle_string_in_array(arr: &mut Vec<Value>, value: &str, present: bool) {
    let exists = arr.iter().any(|v| v.as_str() == Some(value));
    if present && !exists {
        arr.push(Value::String(value.to_string()));
    } else if !present && exists {
        arr.retain(|v| v.as_str() != Some(value));
    }
}

fn apply_ui_sync_op(state: &mut Value, op: &Value, client_id: &str) {
    let kind = op.get("kind").and_then(Value::as_str).unwrap_or("");
    match kind {
        "projects.setExpanded" => {
            if let (Some(cwd), Some(expanded)) = (
                op.get("cwd").and_then(Value::as_str),
                op.get("expanded").and_then(Value::as_bool),
            ) {
                if let Some(arr) = state
                    .pointer_mut("/projects/expandedProjectCwds")
                    .and_then(Value::as_array_mut)
                {
                    toggle_string_in_array(arr, cwd, expanded);
                }
            }
        }
        "projects.setAllExpanded" => {
            if let Some(v) = op.get("expandedProjectCwds").filter(|v| v.is_array()) {
                if let Some(obj) = state
                    .pointer_mut("/projects")
                    .and_then(Value::as_object_mut)
                {
                    obj.insert("expandedProjectCwds".into(), v.clone());
                }
            }
        }
        "projects.setOrder" => {
            if let Some(v) = op.get("projectOrderCwds").filter(|v| v.is_array()) {
                if let Some(obj) = state
                    .pointer_mut("/projects")
                    .and_then(Value::as_object_mut)
                {
                    obj.insert("projectOrderCwds".into(), v.clone());
                }
            }
        }
        "projects.setName" => {
            if let Some(cwd) = op.get("cwd").and_then(Value::as_str) {
                if let Some(map) = state
                    .pointer_mut("/projects/projectNamesByCwd")
                    .and_then(Value::as_object_mut)
                {
                    match op.get("name").and_then(Value::as_str) {
                        Some(name) => {
                            map.insert(cwd.to_string(), Value::String(name.to_string()));
                        }
                        None => {
                            map.remove(cwd);
                        }
                    }
                }
            }
        }
        "projects.setAppearance" => {
            if let Some(cwd) = op.get("cwd").and_then(Value::as_str) {
                if let Some(map) = state
                    .pointer_mut("/projects/projectAppearanceByCwd")
                    .and_then(Value::as_object_mut)
                {
                    match op.get("appearance") {
                        Some(v) if !v.is_null() => {
                            map.insert(cwd.to_string(), v.clone());
                        }
                        _ => {
                            map.remove(cwd);
                        }
                    }
                }
            }
        }
        "projects.setRemoteCollapsed" => {
            if let (Some(key), Some(collapsed)) = (
                op.get("key").and_then(Value::as_str),
                op.get("collapsed").and_then(Value::as_bool),
            ) {
                if let Some(arr) = state
                    .pointer_mut("/projects/remoteCollapsedKeys")
                    .and_then(Value::as_array_mut)
                {
                    toggle_string_in_array(arr, key, collapsed);
                }
            }
        }
        "projects.setRemoteCollapsedAll" => {
            if let Some(v) = op.get("remoteCollapsedKeys").filter(|v| v.is_array()) {
                if let Some(obj) = state
                    .pointer_mut("/projects")
                    .and_then(Value::as_object_mut)
                {
                    obj.insert("remoteCollapsedKeys".into(), v.clone());
                }
            }
        }
        "threads.setNestedOpen" => {
            if let (Some(tid), Some(open)) = (
                op.get("scopedThreadId").and_then(Value::as_str),
                op.get("open").and_then(Value::as_bool),
            ) {
                if let Some(arr) = state
                    .pointer_mut("/threads/nestedOpenThreadIds")
                    .and_then(Value::as_array_mut)
                {
                    toggle_string_in_array(arr, tid, open);
                }
            }
        }
        "threads.setNestedOpenAll" => {
            if let Some(v) = op.get("nestedOpenThreadIds").filter(|v| v.is_array()) {
                if let Some(obj) = state.pointer_mut("/threads").and_then(Value::as_object_mut) {
                    obj.insert("nestedOpenThreadIds".into(), v.clone());
                }
            }
        }
        "threads.setPinnedProjects" => {
            if let Some(v) = op.get("pinnedProjectIds").filter(|v| v.is_array()) {
                if let Some(obj) = state.pointer_mut("/threads").and_then(Value::as_object_mut) {
                    obj.insert("pinnedProjectIds".into(), v.clone());
                }
            }
        }
        "threads.setPinnedThreads" => {
            if let Some(v) = op.get("pinnedThreadIds").filter(|v| v.is_array()) {
                if let Some(obj) = state.pointer_mut("/threads").and_then(Value::as_object_mut) {
                    obj.insert("pinnedThreadIds".into(), v.clone());
                }
            }
        }
        "threads.setPinnedProjectAgents" => {
            if let Some(v) = op.get("pinnedProjectAgentIds").filter(|v| v.is_array()) {
                if let Some(obj) = state.pointer_mut("/threads").and_then(Value::as_object_mut) {
                    obj.insert("pinnedProjectAgentIds".into(), v.clone());
                }
            }
        }
        "threads.markVisited" | "threads.markUnread" => {
            if let (Some(tid), Some(at)) = (
                op.get("threadId").and_then(Value::as_str),
                op.get("visitedAt").and_then(Value::as_str),
            ) {
                if let Some(map) = state
                    .pointer_mut("/threads/lastVisitedAtByThreadId")
                    .and_then(Value::as_object_mut)
                {
                    map.insert(tid.to_string(), Value::String(at.to_string()));
                }
            }
        }
        "threads.setDismissedStatus" => {
            if let Some(tid) = op.get("threadId").and_then(Value::as_str) {
                if let Some(map) = state
                    .pointer_mut("/threads/dismissedThreadStatusKeyByThreadId")
                    .and_then(Value::as_object_mut)
                {
                    match op.get("statusKey").and_then(Value::as_str) {
                        Some(k) => {
                            map.insert(tid.to_string(), Value::String(k.to_string()));
                        }
                        None => {
                            map.remove(tid);
                        }
                    }
                }
            }
        }
        "threads.setDismissedStatusAll" => {
            if let Some(v) = op
                .get("dismissedThreadStatusKeyByThreadId")
                .filter(|v| v.is_object())
            {
                if let Some(obj) = state.pointer_mut("/threads").and_then(Value::as_object_mut) {
                    obj.insert("dismissedThreadStatusKeyByThreadId".into(), v.clone());
                }
            }
        }
        "threads.setProjectExtraPages" => {
            if let (Some(cwd), Some(pages)) = (
                op.get("cwd").and_then(Value::as_str),
                op.get("extraPages").and_then(Value::as_f64),
            ) {
                if let Some(map) = state
                    .pointer_mut("/threads/projectThreadListExtraPagesByCwd")
                    .and_then(Value::as_object_mut)
                {
                    map.insert(cwd.to_string(), json!(pages));
                }
            }
        }
        "threads.setChatSection" => {
            if let Some(obj) = state.pointer_mut("/threads").and_then(Value::as_object_mut) {
                if let Some(expanded) = op.get("expanded").and_then(Value::as_bool) {
                    obj.insert("chatSectionExpanded".into(), json!(expanded));
                }
                if let Some(extra) = op.get("extraPages").and_then(Value::as_f64) {
                    obj.insert("chatThreadListExtraPages".into(), json!(extra));
                }
            }
        }
        "sidebar.patch" => {
            if let (Some(target), Some(patch)) = (
                state.pointer_mut("/sidebar").and_then(Value::as_object_mut),
                op.get("patch").and_then(Value::as_object),
            ) {
                for (k, v) in patch {
                    target.insert(k.clone(), v.clone());
                }
            }
        }
        "appearance.patch" => {
            if let (Some(target), Some(patch)) = (
                state
                    .pointer_mut("/appearance")
                    .and_then(Value::as_object_mut),
                op.get("patch").and_then(Value::as_object),
            ) {
                for (k, v) in patch {
                    target.insert(k.clone(), v.clone());
                }
            }
        }
        "drafts.setPrompt" => {
            if let (Some(tid), Some(text), Some(updated_at)) = (
                op.get("scopedThreadId").and_then(Value::as_str),
                op.get("text").and_then(Value::as_str),
                op.get("updatedAt").and_then(Value::as_str),
            ) {
                if let Some(map) = state
                    .pointer_mut("/drafts/draftPromptByThreadId")
                    .and_then(Value::as_object_mut)
                {
                    if text.is_empty() {
                        map.remove(tid);
                    } else {
                        map.insert(
                            tid.to_string(),
                            json!({
                                "text": text,
                                "updatedAt": updated_at,
                                "editorClientId": client_id,
                            }),
                        );
                    }
                }
            }
        }
        "drafts.upsertDraftThread" => {
            if let Some(tid) = op.get("scopedThreadId").and_then(Value::as_str) {
                if let Some(map) = state
                    .pointer_mut("/drafts/draftThreadsByThreadId")
                    .and_then(Value::as_object_mut)
                {
                    match op.get("draftThread") {
                        Some(v) if !v.is_null() => {
                            map.insert(tid.to_string(), v.clone());
                        }
                        _ => {
                            map.remove(tid);
                        }
                    }
                }
            }
        }
        "drafts.setQueuedTurns" => {
            if let (Some(tid), Some(turns)) = (
                op.get("scopedThreadId").and_then(Value::as_str),
                op.get("turns").filter(|v| v.is_array()),
            ) {
                if let Some(map) = state
                    .pointer_mut("/drafts/queuedTurnsByThreadId")
                    .and_then(Value::as_object_mut)
                {
                    if turns.as_array().is_some_and(|a| a.is_empty()) {
                        map.remove(tid);
                    } else {
                        map.insert(tid.to_string(), turns.clone());
                    }
                }
            }
        }
        _ => {}
    }
}

fn thread_workspace(state: &AppState, payload: &Value) -> Result<std::path::PathBuf, RpcError> {
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| RpcError::with_code("Missing required field: threadId", "INVALID_INPUT"))?;
    crate::pr_auto_fix::resolve_thread_cwd(state, thread_id)
        .map(|(_, cwd)| std::path::PathBuf::from(cwd))
}

// The stored document contains credentials. Only copy public contract fields.
fn mcp_connector_list(bytes: &[u8]) -> Result<Value, RpcError> {
    if bytes.is_empty() {
        return Ok(Value::Array(Vec::new()));
    }
    let invalid = || RpcError::new("Unrecognized saved connector document.");
    let doc: Value = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    let entries = doc["connectors"]
        .as_array()
        .filter(|_| doc["version"] == 1)
        .ok_or_else(invalid)?;
    let mut list = Vec::new();
    for entry in entries {
        let mut public = serde_json::Map::new();
        let fields = [
            "connectorId",
            "name",
            "url",
            "serverName",
            "createdAt",
            "updatedAt",
        ];
        if !fields
            .iter()
            .all(|key| entry[*key].as_str().is_some_and(|v| !v.is_empty()))
            || !matches!(entry["status"].as_str(), Some("connected" | "needs-auth"))
        {
            continue;
        }
        let oauth = &entry["oauth"];
        match entry["authKind"].as_str() {
            Some("none") if oauth.is_null() => {}
            Some("oauth")
                if oauth["clientInformation"]["client_id"].is_string()
                    && oauth["tokens"]["access_token"].is_string()
                    && oauth["discovery"]["authorizationServerUrl"].is_string() => {}
            _ => continue,
        }
        for key in fields.into_iter().chain(["authKind", "status"]) {
            public.insert(key.into(), entry[key].clone());
        }
        public.insert("presetId".into(), json!(entry["presetId"].as_str()));
        public.insert("usesOwnOAuthApp".into(), json!(oauth["userClient"] == true));
        list.push(Value::Object(public));
    }
    Ok(Value::Array(list))
}

#[test]
fn saved_connector_list_excludes_secrets_and_unreadable_entries() {
    let doc = json!({"version":1,"connectors":[null,{
        "connectorId":"one","name":"Example","url":"https://example.org/mcp","serverName":"example",
        "createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-01T00:00:00Z",
        "authKind":"oauth","status":"needs-auth","extra":"private",
        "oauth":{"userClient":true,"clientInformation":{"client_id":"private"},
            "tokens":{"access_token":"private"},"discovery":{"authorizationServerUrl":"https://example.org"}}
    }]});
    let result = mcp_connector_list(doc.to_string().as_bytes()).unwrap();
    assert_eq!(result.as_array().unwrap().len(), 1);
    assert_eq!(result[0]["usesOwnOAuthApp"], true);
    assert_eq!(result[0]["status"], "needs-auth");
    assert!(!result.to_string().contains("private"));
    assert!(mcp_connector_list(br#"{"version":2,"connectors":[]}"#).is_err());
}

fn discover_mcp_servers(home_dir: &std::path::Path, cwd: &std::path::Path) -> Vec<Value> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let candidates = [
        cwd.join(".mcp.json"),
        home_dir.join(".claude.json"),
        home_dir.join(".gemini").join("settings.json"),
    ];
    for cfg_path in candidates {
        let Ok(raw) = std::fs::read_to_string(&cfg_path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if let Some(map) = val.get("mcpServers").and_then(Value::as_object) {
            for (name, spec) in map {
                if seen.insert(name.clone()) {
                    out.push(json!({
                        "name": name,
                        "status": "configured",
                        "source": cfg_path.to_string_lossy(),
                        "command": spec.get("command").and_then(Value::as_str),
                        "url": spec.get("url").and_then(Value::as_str),
                    }));
                }
            }
        }
    }
    out
}

fn parse_frontmatter_field(content: &str, key: &str) -> Option<String> {
    let rest = content.strip_prefix("---")?;
    let end = rest.find("\n---")?;
    let header = &rest[..end];
    for line in header.lines() {
        if let Some(val) = line.strip_prefix(&format!("{key}:")) {
            let trimmed = val.trim().trim_matches('"').trim_matches('\'');
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn device_availability() -> Value {
    if cfg!(target_os = "macos") {
        json!({
            "kind": "setup-required",
            "steps": [],
        })
    } else {
        json!({
            "kind": "unsupported-platform",
            "platform": node_platform(),
        })
    }
}

/// Computer surface methods that drive the desktop. This server only observes it (see
/// `observation.rs`), so these fail with the TypeScript server's no-backend message instead of
/// an unknown-method error.
const COMPUTER_CONTROL_METHODS: &[&str] = &[
    "computer.provision",
    "computer.setControlEnabled",
    "computer.launchApp",
    "computer.click",
    "computer.doubleClick",
    "computer.rightClick",
    "computer.moveCursor",
    "computer.drag",
    "computer.scroll",
    "computer.typeText",
    "computer.pressKey",
    "computer.hotkey",
    "computer.setValue",
    "computer.selectText",
    "computer.performAction",
    "computer.input.click",
    "computer.input.scroll",
    "computer.input.key",
];
const COMPUTER_CONTROL_UNSUPPORTED: &str = "No computer backend is available on this server.";

/// Device pane methods that drive a simulator; observation methods are handled separately.
const DEVICE_CONTROL_METHODS: &[&str] = &[
    "device.boot",
    "device.shutdown",
    "device.attach",
    "device.detach",
    "device.tap",
    "device.swipe",
    "device.typeText",
    "device.keyEvent",
    "device.pressButton",
    "device.installApp",
    "device.launchApp",
    "device.openUrl",
    "device.scrollToElement",
    "device.startRecording",
    "device.stopRecording",
];
const DEVICE_CONTROL_UNSUPPORTED: &str =
    "The device pane requires macOS with Xcode and an iOS simulator runtime.";

async fn computer_status_snapshot(state: &AppState, method: &str) -> Value {
    // A configured endpoint is not evidence of a live, authorized host.
    let configured = std::env::var("SAINT_CUA_HOST_SOCKET").is_ok_and(|s| !s.trim().is_empty());
    let mut observation = if configured {
        tokio::time::timeout(std::time::Duration::from_secs(3),
            super::observation::observe(state, method, &Value::Null))
            .await.ok().and_then(Result::ok).unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let availability = if let Some(value) = observation.get("availability") {
        value.clone()
    } else if !configured && !cfg!(target_os = "macos") {
        json!({ "kind": "unsupported-platform", "platform": node_platform() })
    } else {
        json!({
            "kind": "backend-unavailable",
            "message": "Computer control host helper is not connected.",
        })
    };
    let connected = availability["kind"] == "available";
    let mut status = json!({
        "provisionable": false,
        "computerId": "desktop",
        "availability": availability,
        "health": {
            "status": if connected { "connected" } else { "unavailable" },
            "consecutiveFailures": 0,
            "reconnects": 0,
            "captureAvailable": connected,
        },
        // This server observes the desktop through the host helper but does not drive it:
        // input, clipboard, focus and raise stay false so no surface offers control it cannot
        // perform (see `COMPUTER_CONTROL_METHODS`).
        "capabilities": {
            "windows": connected,
            "windowBounds": connected,
            "stacking": false,
            "capture": connected,
            "input": false,
            "clipboard": false,
            "focus": false,
            "raise": false,
            "ghostCursor": false,
            "visibleDesktop": connected,
        },
        "inputStopped": false,
    });
    if method == "computer.getThreadState" {
        status["windows"] = observation.get_mut("windows").map(Value::take).unwrap_or_else(||json!([]));
        status["screenSize"] = observation.get_mut("screenSize").map(Value::take)
            .unwrap_or_else(||json!({"width":1,"height":1}));
    }
    status
}

fn default_economy_settings() -> Value {
    json!({
        "idleMinutes": 10,
        "warnUsedPct": 85,
        "criticalUsedPct": 95,
        "seatCap": Value::Null,
        "hubShared": [],
    })
}

type MemoryReading = (u64, u64, Option<f64>);

pub(super) async fn host_memory_sample(_state: &AppState) -> Result<MemoryReading, RpcError> {
    #[cfg(test)]
    if let Some(sample) = _state.test_host_memory {
        return Ok(sample);
    }
    tokio::task::spawn_blocking(read_host_memory_metrics)
        .await
        .map_err(|e| RpcError::new(format!("Host memory sampling failed: {e}")))
}

fn economy_admission(
    eco: &Value,
    (total, used, stall): MemoryReading,
    seats: usize,
) -> (&'static str, Option<String>) {
    let percent = if total > 0 {
        100.0 * used as f64 / total as f64
    } else {
        0.0
    };
    let stall = stall.unwrap_or_default();
    let level = if percent >= eco["criticalUsedPct"].as_f64().unwrap_or(95.0) || stall >= 40.0 {
        "critical"
    } else if percent >= eco["warnUsedPct"].as_f64().unwrap_or(85.0) || stall >= 10.0 {
        "warn"
    } else {
        "ok"
    };
    let reason = if level == "critical" {
        Some("Host memory is critical; new flow steps are refused until it recovers.".into())
    } else if let Some(cap) = eco["seatCap"].as_u64().filter(|cap| seats as u64 >= *cap) {
        Some(format!(
            "All {cap} agent seats are in use; this step starts when one frees up."
        ))
    } else if level == "warn" {
        Some("Host memory is under pressure; this step is queued.".into())
    } else {
        None
    };
    (level, reason)
}

async fn running_threads(state: &AppState) -> HashSet<String> {
    let mut ids = state.turn_runtime.active_thread_ids().await;
    ids.extend(state.active_turn_cancels.lock().await.keys().cloned());
    ids
}

fn seat_count(state: &AppState, mut ids: HashSet<String>) -> Result<usize, RpcError> {
    if let Some(db) = &state.db {
        ids.extend(
            db.lock()
                .map_err(|_| RpcError::new("Session database lock poisoned"))?
                .economy_seat_ids()
                .map_err(|e| RpcError::new(e.to_string()))?,
        );
    }
    Ok(ids.len())
}

pub(super) async fn flow_admission(
    state: &AppState,
    memory: MemoryReading,
) -> Result<Option<String>, RpcError> {
    let settings = load_settings(state);
    let eco = &settings["economy"];
    let seats = if eco["seatCap"].is_u64() {
        seat_count(state, running_threads(state).await)?
    } else {
        0
    };
    Ok(economy_admission(eco, memory, seats).1)
}

async fn build_economy_status(state: &Arc<AppState>) -> Result<Value, RpcError> {
    let mut eco = default_economy_settings();
    if let Some(saved) = load_settings(state)
        .get("economy")
        .filter(|v| v.is_object())
    {
        deep_merge(&mut eco, saved.clone());
    }
    let (total_mb, used_mb, stall_pct) = host_memory_sample(state).await?;
    let self_pid = std::process::id();
    let self_rss_mb = read_pid_rss_mb(self_pid);

    let mut processes: Vec<Value> = Vec::new();
    let mut total_agent_rss_mb = self_rss_mb;
    processes.push(json!({
        "pid": self_pid,
        "threadId": Value::Null,
        "label": "saint-server",
        "rssMb": self_rss_mb,
        "cpuPct": 0.0,
    }));

    for p in state.dev_servers.lock().await.values() {
        if let Some(pid) = p.child.id() {
            let rss = read_pid_rss_mb(pid);
            total_agent_rss_mb = total_agent_rss_mb.saturating_add(rss);
            processes.push(json!({
                "pid": pid,
                "threadId": Value::Null,
                "label": p.name,
                "rssMb": rss,
                "cpuPct": 0.0,
            }));
        }
    }
    for term in state.terminal.list_snapshots() {
        if term.status == "running" {
            if let Some(pid) = term.pid {
                let rss = read_pid_rss_mb(pid);
                total_agent_rss_mb = total_agent_rss_mb.saturating_add(rss);
                processes.push(json!({
                    "pid": pid,
                    "threadId": term.thread_id,
                    "label": format!("terminal:{}", term.terminal_id),
                    "rssMb": rss,
                    "cpuPct": 0.0,
                }));
            }
        }
    }

    let running_turn_ids = running_threads(state).await;
    let resumable_ids: HashSet<String> = state
        .claude_sessions
        .lock()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();

    let mut agents: Vec<Value> = Vec::new();
    if let Some(db_mutex) = &state.db {
        if let Ok(db) = db_mutex.lock() {
            if let Ok(sessions) = db.economy_sessions() {
                let mut seen = HashSet::new();
                for (s, persisted_cursor) in sessions {
                    seen.insert(s.thread_id.clone());
                    let is_active =
                        running_turn_ids.contains(&s.thread_id) || s.status == "running";
                    let agent_state = if is_active {
                        "active"
                    } else if s.status == "closed" || s.status == "hibernated" {
                        "hibernated"
                    } else {
                        "idle"
                    };
                    agents.push(json!({
                        "threadId": s.thread_id,
                        "provider": s.provider_name.unwrap_or_else(|| "claudeAgent".to_string()),
                        "state": agent_state,
                        "lastSeenAt": s.updated_at,
                        "hibernatedAt": if agent_state == "hibernated" { json!(s.updated_at) } else { Value::Null },
                        "resumable": resumable_ids.contains(&s.thread_id) || persisted_cursor,
                        "rssMb": Value::Null,
                        "cpuPct": Value::Null,
                    }));
                }
                for tid in &running_turn_ids {
                    if !seen.contains(tid) {
                        agents.push(json!({
                            "threadId": tid,
                            "provider": "claudeAgent",
                            "state": "active",
                            "lastSeenAt": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                            "hibernatedAt": Value::Null,
                            "resumable": true,
                            "rssMb": Value::Null,
                            "cpuPct": Value::Null,
                        }));
                    }
                }
            }
        }
    }

    let active_seats = seat_count(state, running_turn_ids)?;
    let (level, admission) = economy_admission(&eco, (total_mb, used_mb, stall_pct), active_seats);
    let sample = json!({
        "at": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "totalMb": total_mb,
        "usedMb": used_mb,
        "stallPct": stall_pct,
        "agentRssMb": total_agent_rss_mb,
        "level": level,
    });

    Ok(json!({
        "settings": eco,
        "latest": sample,
        "samples": [sample],
        "seatsUsed": active_seats,
        "admission": admission,
        "agents": agents,
        "processes": processes,
        "hub": [],
    }))
}

fn read_host_memory_metrics() -> (u64, u64, Option<f64>) {
    #[cfg(target_os = "linux")]
    {
        let mut total_kb = 0u64;
        let mut avail_kb = 0u64;
        if let Ok(content) = std::fs::read_to_string("/proc/meminfo") {
            for line in content.lines() {
                if let Some(rest) = line.strip_prefix("MemTotal:") {
                    total_kb = rest
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
                    avail_kb = rest
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                }
            }
        }
        let total_mb = total_kb / 1024;
        let used_mb = total_kb.saturating_sub(avail_kb) / 1024;
        let stall_pct = std::fs::read_to_string("/proc/pressure/memory")
            .ok()
            .and_then(|raw| {
                raw.lines().find(|l| l.starts_with("some ")).and_then(|l| {
                    l.split_whitespace()
                        .find_map(|tok| tok.strip_prefix("avg10="))
                        .and_then(|v| v.parse::<f64>().ok())
                })
            });
        (total_mb, used_mb, stall_pct)
    }
    #[cfg(target_os = "macos")]
    {
        let total_bytes = std::process::Command::new("sysctl")
            .args(["-n", "hw.memsize"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .trim()
                    .parse::<u64>()
                    .ok()
            })
            .unwrap_or(0);
        let total_mb = total_bytes / (1024 * 1024);
        let mut used_mb = 0u64;
        if let Ok(out) = std::process::Command::new("vm_stat").output() {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                let page_size: u64 = text
                    .lines()
                    .next()
                    .and_then(|l| {
                        l.split("page size of ")
                            .nth(1)?
                            .split_whitespace()
                            .next()?
                            .parse()
                            .ok()
                    })
                    .unwrap_or(16384);
                let mut active_pages = 0u64;
                let mut wired_pages = 0u64;
                let mut compressed_pages = 0u64;
                for line in text.lines() {
                    let parse_val = |l: &str| -> u64 {
                        l.split(':')
                            .nth(1)
                            .map(|v| v.trim().trim_end_matches('.').parse().unwrap_or(0))
                            .unwrap_or(0)
                    };
                    if line.starts_with("Pages active:") {
                        active_pages = parse_val(line);
                    } else if line.starts_with("Pages wired down:") {
                        wired_pages = parse_val(line);
                    } else if line.starts_with("Pages occupied by compressor:") {
                        compressed_pages = parse_val(line);
                    }
                }
                used_mb = (active_pages + wired_pages + compressed_pages).saturating_mul(page_size)
                    / (1024 * 1024);
            }
        }
        return (total_mb, used_mb.min(total_mb), None);
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        const MB: u64 = 1024 * 1024;
        saint_providers::host_memory::host_memory_bytes()
            .map(|(total, used)| (total / MB, used / MB, None))
            .unwrap_or((0, 0, None))
    }
}

fn read_pid_rss_mb(pid: u32) -> u64 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(content) = std::fs::read_to_string(format!("/proc/{pid}/status")) {
            for line in content.lines() {
                if let Some(rest) = line.strip_prefix("VmRSS:") {
                    if let Some(kb) = rest
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse::<u64>().ok())
                    {
                        return kb / 1024;
                    }
                }
            }
        }
        0
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &pid.to_string()])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .trim()
                    .parse::<u64>()
                    .ok()
            })
            .map(|kb| kb / 1024)
            .unwrap_or(0)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        saint_providers::host_memory::process_rss_bytes(pid)
            .map(|bytes| bytes / (1024 * 1024))
            .unwrap_or(0)
    }
}

fn parse_provider_model_effort(model_json: Option<&str>) -> (String, String, Option<String>) {
    let Some(raw) = model_json else {
        return ("unknown".to_string(), "unknown".to_string(), None);
    };
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return ("unknown".to_string(), "unknown".to_string(), None);
    };
    let raw_provider = val["provider"].as_str().unwrap_or("unknown");
    let provider = match raw_provider {
        "gemini" => "antigravity",
        "kilo" => "opencode",
        other => other,
    }
    .to_string();
    let model = val["model"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("unknown")
        .to_string();
    let effort = val
        .pointer("/options/effort")
        .or_else(|| val.pointer("/options/reasoningEffort"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(ToString::to_string);
    (provider, model, effort)
}

fn is_valid_provider_kind(p: &str) -> bool {
    matches!(
        p,
        "codex"
            | "claudeAgent"
            | "antigravity"
            | "cursor"
            | "grok"
            | "droid"
            | "opencode"
            | "devin"
    )
}

/// TS `HEATMAP_WINDOW_DAYS`: about nine months, GitHub-style contribution grid.
const HEATMAP_WINDOW_DAYS: i64 = 274;
const HEATMAP_LEVELS: usize = 4;

/// TS `heatmapIntensity`: a day's rank among active days, so skewed data still spreads
/// across all four levels and ties share a level.
fn heatmap_intensity(count: u64, sorted_active_counts: &[u64]) -> u64 {
    if count == 0 || sorted_active_counts.is_empty() {
        return 0;
    }
    let rank = sorted_active_counts.partition_point(|&c| c <= count);
    let level = (rank * HEATMAP_LEVELS).div_ceil(sorted_active_counts.len());
    level.clamp(1, HEATMAP_LEVELS) as u64
}

/// TS `buildHeatmap`: the window ending today, intensity ranked within the window.
fn build_heatmap(
    count_by_day: &BTreeMap<chrono::NaiveDate, u64>,
    today: chrono::NaiveDate,
) -> Vec<Value> {
    let window_start = today - chrono::Duration::days(HEATMAP_WINDOW_DAYS - 1);
    let mut active: Vec<u64> = count_by_day
        .range(window_start..=today)
        .map(|(_, &c)| c)
        .filter(|&c| c > 0)
        .collect();
    active.sort_unstable();
    (0..HEATMAP_WINDOW_DAYS)
        .map(|offset| {
            let d = window_start + chrono::Duration::days(offset);
            let count = count_by_day.get(&d).copied().unwrap_or(0);
            json!({
                "day": d.format("%Y-%m-%d").to_string(),
                "count": count,
                "weekday": d.weekday().num_days_from_sunday() as i64,
                "intensity": heatmap_intensity(count, &active),
            })
        })
        .collect()
}

/// TS `formatHour` + `arcName` label for the peak hour.
fn peak_hour_label(hour: usize) -> String {
    let h = hour % 24;
    let clock = match h {
        0 => "12 AM".to_string(),
        12 => "12 PM".to_string(),
        h if h < 12 => format!("{h} AM"),
        h => format!("{} PM", h - 12),
    };
    let arc = match h {
        0..=4 => "Late-Night Dev Arc",
        5..=8 => "Early Bird Arc",
        9..=11 => "Morning Arc",
        12..=16 => "Afternoon Arc",
        17..=20 => "Evening Arc",
        _ => "Night Owl Arc",
    };
    format!("{clock} · {arc}")
}

fn profile_handle(name: &str) -> String {
    let slug: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    format!("@{}", if slug.is_empty() { "saint" } else { &slug })
}

async fn build_profile_stats(state: &Arc<AppState>, utc_offset_minutes: i64) -> Value {
    let now = Utc::now();
    let offset = chrono::Duration::minutes(utc_offset_minutes);
    let local_now = now + offset;
    let today_date = local_now.date_naive();
    let today = today_date.format("%Y-%m-%d").to_string();

    let home_basename = state
        .config
        .home_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("user")
        .to_string();
    let initials = derive_initials(&home_basename);

    let raw = state
        .db
        .as_ref()
        .and_then(|db| db.lock().ok()?.query_stats_raw_data().ok())
        .unwrap_or_default();

    let project_map: HashMap<&str, &saint_sqlite::repo::StatsProjectRow> = raw
        .projects
        .iter()
        .map(|p| (p.project_id.as_str(), p))
        .collect();
    let thread_map: HashMap<&str, &saint_sqlite::repo::StatsThreadRow> = raw
        .threads
        .iter()
        .map(|t| (t.thread_id.as_str(), t))
        .collect();

    let mut day_counts: BTreeMap<chrono::NaiveDate, u64> = BTreeMap::new();
    let mut hour_counts = [0u64; 24];
    let mut prompts_today = 0u64;
    let mut provider_counts: HashMap<String, u64> = HashMap::new();
    let mut model_counts: HashMap<(String, String), u64> = HashMap::new();
    let mut effort_counts: HashMap<String, u64> = HashMap::new();
    let mut proj_prompts: HashMap<String, (u64, HashSet<String>, HashSet<String>, String)> =
        HashMap::new();

    for prompt in &raw.prompts {
        if let Ok(dt) = DateTime::parse_from_rfc3339(&prompt.created_at) {
            let local_dt = dt.with_timezone(&Utc) + offset;
            let date = local_dt.date_naive();
            *day_counts.entry(date).or_insert(0) += 1;
            hour_counts[local_dt.hour() as usize] += 1;
            if date == today_date {
                prompts_today += 1;
            }
            if let Some(thread) = thread_map.get(prompt.thread_id.as_str()) {
                let (prov, model, effort) =
                    parse_provider_model_effort(thread.model_selection_json.as_deref());
                *provider_counts.entry(prov.clone()).or_insert(0) += 1;
                *model_counts.entry((prov, model)).or_insert(0) += 1;
                if let Some(eff) = effort {
                    *effort_counts.entry(eff).or_insert(0) += 1;
                }
                if let Some(proj) = project_map.get(thread.project_id.as_str()) {
                    if proj.kind == "project" {
                        let entry =
                            proj_prompts
                                .entry(proj.project_id.clone())
                                .or_insert_with(|| {
                                    (0, HashSet::new(), HashSet::new(), prompt.created_at.clone())
                                });
                        entry.0 += 1;
                        entry.1.insert(thread.thread_id.clone());
                        entry.2.insert(date.format("%Y-%m-%d").to_string());
                        if prompt.created_at > entry.3 {
                            entry.3 = prompt.created_at.clone();
                        }
                    }
                }
            }
        }
    }

    // Build streaks from day_counts.
    let mut longest_streak = 0u64;
    let mut run = 0u64;
    let mut prev_day: Option<chrono::NaiveDate> = None;
    for (&day, &cnt) in &day_counts {
        if cnt == 0 {
            continue;
        }
        if prev_day.is_some_and(|p| p.succ_opt() == Some(day)) {
            run += 1;
        } else {
            run = 1;
        }
        longest_streak = longest_streak.max(run);
        prev_day = Some(day);
    }
    let mut current_streak = 0u64;
    let mut cursor = if day_counts.get(&today_date).copied().unwrap_or(0) > 0 {
        Some(today_date)
    } else {
        today_date.pred_opt()
    };
    while let Some(d) = cursor {
        if day_counts.get(&d).copied().unwrap_or(0) > 0 {
            current_streak += 1;
            cursor = d.pred_opt();
        } else {
            break;
        }
    }

    let heatmap = build_heatmap(&day_counts, today_date);

    let total_prompts = raw.prompts.len() as u64;
    // Peak hour: the single busiest local hour (TS `activeHours`).
    let mut best_hour: Option<usize> = None;
    let mut best_hour_count = 0u64;
    for (h, &c) in hour_counts.iter().enumerate() {
        if c > best_hour_count {
            best_hour_count = c;
            best_hour = Some(h);
        }
    }
    let (active_start, active_end, active_turns, active_label) = match best_hour {
        Some(h) => (
            Value::from(h as i64),
            Value::Null,
            best_hour_count,
            Value::String(peak_hour_label(h)),
        ),
        None => (Value::Null, Value::Null, 0, Value::Null),
    };

    // Provider/model shares.
    let mut model_rows: Vec<(String, String, u64)> = model_counts
        .into_iter()
        .map(|((p, m), c)| (p, m, c))
        .collect();
    model_rows.sort_by_key(|a| std::cmp::Reverse(a.2));
    let provider_models: Vec<Value> = model_rows
        .into_iter()
        .take(10)
        .map(|(p, m, c)| {
            let prov = if is_valid_provider_kind(&p) {
                p.clone()
            } else {
                "unknown".to_string()
            };
            let pct = if total_prompts > 0 {
                ((c as f64 / total_prompts as f64) * 1000.0).round() / 10.0
            } else {
                0.0
            };
            json!({
                "provider": prov,
                "instanceId": prov,
                "model": m,
                "turnCount": c,
                "percent": pct,
            })
        })
        .collect();

    let (top_provider, top_provider_pct) = provider_counts
        .into_iter()
        .filter(|(p, _)| is_valid_provider_kind(p))
        .max_by_key(|(_, c)| *c)
        .map(|(p, c)| {
            let pct = if total_prompts > 0 {
                ((c as f64 / total_prompts as f64) * 1000.0).round() / 10.0
            } else {
                0.0
            };
            (Value::String(p), Value::from(pct))
        })
        .unwrap_or((Value::Null, Value::Null));

    let total_effort: u64 = effort_counts.values().sum();
    let (top_reasoning, top_reasoning_pct) = effort_counts
        .into_iter()
        .max_by_key(|(_, c)| *c)
        .map(|(e, c)| {
            let pct = if total_effort > 0 {
                ((c as f64 / total_effort as f64) * 1000.0).round() / 10.0
            } else {
                0.0
            };
            (Value::String(e), Value::from(pct))
        })
        .unwrap_or((Value::Null, Value::Null));

    let most_worked_project = proj_prompts
        .into_iter()
        .max_by_key(|(_, (cnt, _, _, _))| *cnt)
        .and_then(|(pid, (cnt, tids, days, last_at))| {
            let proj = project_map.get(pid.as_str())?;
            Some(json!({
                "projectId": proj.project_id,
                "title": proj.title,
                "workspaceRoot": proj.workspace_root,
                "promptCount": cnt,
                "threadCount": tids.len(),
                "activeDays": days.len(),
                "lastWorkedAt": last_at,
            }))
        })
        .unwrap_or(Value::Null);

    // Pull primary live quota snapshot (if any provider has an active window).
    let mut quota = json!({
        "status": "unavailable",
        "provider": Value::Null,
        "window": Value::Null,
        "usedPercent": Value::Null,
        "resetsAt": Value::Null,
        "planName": Value::Null,
    });
    let snapshots = crate::provider_usage::list_provider_usage(state.clone(), false, None).await;
    for snap in &snapshots {
        if snap["status"].as_str() == Some("ok") {
            if let Some(lim) = snap["limits"].as_array().and_then(|a| a.first()) {
                quota = json!({
                    "status": "available",
                    "provider": snap["provider"],
                    "window": lim["window"],
                    "usedPercent": lim["usedPercent"],
                    "resetsAt": lim["resetsAt"],
                    "planName": snap["planName"],
                });
                break;
            }
        }
    }

    json!({
        "generatedAt": now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "timezone": {
            "utcOffsetMinutes": utc_offset_minutes,
            "today": today,
        },
        "identity": {
            "homeDirBasename": home_basename,
            "initials": if initials.is_empty() { "U".to_string() } else { initials },
            "defaultHandle": profile_handle(&home_basename),
        },
        "activity": {
            "currentStreakDays": current_streak,
            "longestStreakDays": longest_streak,
            "totalPromptsSent": total_prompts,
            "totalThreads": raw.threads.len(),
            "promptsToday": prompts_today,
            "heatmapMetric": "prompts",
            "heatmap": heatmap,
        },
        "activeHours": {
            "startHour": active_start,
            "endHour": active_end,
            "turnCount": active_turns,
            "label": active_label,
        },
        "insights": {
            "topProvider": top_provider,
            "topProviderPercent": top_provider_pct,
            "topReasoning": top_reasoning,
            "topReasoningPercent": top_reasoning_pct,
            "skillsExplored": 0,
            "totalSkillsUsed": 0,
        },
        "providerModels": provider_models,
        "skills": [],
        "mostUsedSkill": Value::Null,
        "mostWorkedProject": most_worked_project,
        "quota": quota,
    })
}

fn token_rows(
    state: &AppState,
    range: Option<(&str, &str)>,
) -> Result<Vec<saint_sqlite::token_stats::TokenDelta>, RpcError> {
    state
        .db
        .as_ref()
        .ok_or_else(|| RpcError::new("Database unavailable"))?
        .lock()
        .map_err(|_| RpcError::new("Database lock poisoned"))?
        .token_deltas(range)
        .map_err(|e| RpcError::new(e.to_string()))
}

fn build_profile_token_stats(
    state: &Arc<AppState>,
    utc_offset_minutes: i64,
) -> Result<Value, RpcError> {
    let mut provider_totals = BTreeMap::<String, u64>::new();
    let mut model_totals = BTreeMap::<(String, String, String), u64>::new();
    let mut daily = BTreeMap::new();
    let mut total_tokens = 0u64;
    let offset = chrono::Duration::minutes(utc_offset_minutes.clamp(-1440, 1440));
    for row in token_rows(state, None)? {
        if !matches!(row.origin.as_deref(), None | Some("user")) {
            continue;
        }
        let Ok(dt) = DateTime::parse_from_rfc3339(&row.created_at) else {
            continue;
        };
        let day = (dt.with_timezone(&Utc) + offset).date_naive();
        *daily.entry(day).or_insert(0u64) += row.tokens;
        total_tokens += row.tokens;
        let provider = if is_valid_provider_kind(&row.provider) {
            *provider_totals.entry(row.provider.clone()).or_default() += row.tokens;
            row.provider
        } else {
            "unknown".into()
        };
        *model_totals
            .entry((provider, row.instance, row.model))
            .or_default() += row.tokens;
    }
    let mut providers_with_tokens: Vec<_> = provider_totals.keys().cloned().collect();
    providers_with_tokens.sort_by_key(|p| std::cmp::Reverse(provider_totals[p]));
    let peak = daily.iter().rev().max_by_key(|(_, count)| *count);
    // Providers the user ran turns with but that report no token totals (TS
    // `unavailableProviders`), so the UI can say so instead of under-reporting them.
    let providers_with_turns: std::collections::BTreeSet<String> = state
        .db
        .as_ref()
        .and_then(|db| db.lock().ok()?.query_stats_raw_data().ok())
        .map(|raw| {
            raw.threads
                .iter()
                .map(|t| parse_provider_model_effort(t.model_selection_json.as_deref()).0)
                .filter(|p| is_valid_provider_kind(p))
                .collect()
        })
        .unwrap_or_default();
    let unavailable_providers: Vec<String> = providers_with_turns
        .into_iter()
        .filter(|p| !provider_totals.contains_key(p))
        .collect();
    let heatmap = build_heatmap(&daily, (Utc::now() + offset).date_naive());
    let pct = |n: u64| ((n as f64 / total_tokens.max(1) as f64) * 1000.).round() / 10.;
    let top_prov = providers_with_tokens.first();
    let top_pct = top_prov.map(|p| pct(provider_totals[p]));
    let mut models: Vec<_> = model_totals.into_iter().collect();
    models.sort_by_key(|(_, tokens)| std::cmp::Reverse(*tokens));
    let models:Vec<_>=models.into_iter().take(8).map(|((provider,instance,model),tokens)|json!({"provider":provider,"instanceId":instance,"model":model,"tokens":tokens,"percent":pct(tokens)})).collect();
    Ok(json!({
        "available": total_tokens>0,
        "lifetimeTotalTokens": (total_tokens>0).then_some(total_tokens),
        "peakDayTokens": peak.map(|(_,n)|*n),
        "peakDay": peak.map(|(day,_)|day.to_string()),
        "providers": providers_with_tokens,
        "unavailableProviders": unavailable_providers,
        "topProvider": top_prov,
        "topProviderPercent": top_pct,
        "models": models,
        "heatmapMetric": "tokens",
        "heatmap": heatmap,
    }))
}

fn build_provider_contributions(
    state: &Arc<AppState>,
    provider: &str,
    utc_offset_minutes: i64,
) -> Value {
    let now = Utc::now();
    let offset = chrono::Duration::minutes(utc_offset_minutes);
    let raw = state
        .db
        .as_ref()
        .and_then(|db| db.lock().ok()?.query_stats_raw_data().ok())
        .unwrap_or_default();
    let project_map: HashMap<&str, &str> = raw
        .projects
        .iter()
        .map(|p| (p.project_id.as_str(), p.title.as_str()))
        .collect();
    let thread_map: HashMap<&str, &saint_sqlite::repo::StatsThreadRow> = raw
        .threads
        .iter()
        .map(|t| (t.thread_id.as_str(), t))
        .collect();

    let compute_window = |label: &str, hours: i64| -> Value {
        let cutoff = now - chrono::Duration::hours(hours);
        let mut turn_count = 0u64;
        let mut sessions: HashSet<String> = HashSet::new();
        let mut thread_hours: HashMap<String, HashSet<u32>> = HashMap::new();
        let mut bucket_threads: HashMap<i64, HashSet<String>> = HashMap::new();
        let mut proj_counts: HashMap<String, u64> = HashMap::new();
        let mut model_counts: HashMap<String, u64> = HashMap::new();

        for prompt in &raw.prompts {
            let Ok(dt) = DateTime::parse_from_rfc3339(&prompt.created_at) else {
                continue;
            };
            let utc_dt = dt.with_timezone(&Utc);
            if utc_dt < cutoff {
                continue;
            }
            let Some(thread) = thread_map.get(prompt.thread_id.as_str()) else {
                continue;
            };
            let (prov, model, _) =
                parse_provider_model_effort(thread.model_selection_json.as_deref());
            if prov != provider {
                continue;
            }
            turn_count += 1;
            sessions.insert(thread.thread_id.clone());
            let local_dt = utc_dt + offset;
            thread_hours
                .entry(thread.thread_id.clone())
                .or_default()
                .insert(local_dt.hour());
            let bucket = utc_dt.timestamp() / 600;
            bucket_threads
                .entry(bucket)
                .or_default()
                .insert(thread.thread_id.clone());
            let pname = project_map
                .get(thread.project_id.as_str())
                .copied()
                .unwrap_or("Project");
            *proj_counts.entry(pname.to_string()).or_insert(0) += 1;
            *model_counts.entry(model).or_insert(0) += 1;
        }

        let long_threads: HashSet<&String> = thread_hours
            .iter()
            .filter(|(_, hrs)| hrs.len() >= 8)
            .map(|(tid, _)| tid)
            .collect();
        let long_turns = raw
            .prompts
            .iter()
            .filter(|p| {
                DateTime::parse_from_rfc3339(&p.created_at)
                    .ok()
                    .is_some_and(|dt| dt.with_timezone(&Utc) >= cutoff)
                    && long_threads.contains(&p.thread_id)
            })
            .count() as u64;
        let long_pct = if turn_count > 0 {
            ((long_turns as f64 / turn_count as f64) * 1000.0).round() / 10.0
        } else {
            0.0
        };
        let peak_concurrent = bucket_threads
            .values()
            .map(|s| s.len() as u64)
            .max()
            .unwrap_or(0);

        let top_shares = |counts: HashMap<String, u64>| -> Vec<Value> {
            let mut items: Vec<(String, u64)> = counts.into_iter().collect();
            items.sort_by_key(|a| std::cmp::Reverse(a.1));
            items
                .into_iter()
                .take(5)
                .map(|(name, cnt)| {
                    let pct = if turn_count > 0 {
                        ((cnt as f64 / turn_count as f64) * 1000.0).round() / 10.0
                    } else {
                        0.0
                    };
                    json!({ "name": name, "percent": pct, "count": cnt })
                })
                .collect()
        };

        json!({
            "window": label,
            "turnCount": turn_count,
            "sessionCount": sessions.len(),
            "longSessionPercent": long_pct,
            "highContextPercent": 0.0,
            "peakConcurrentSessions": peak_concurrent,
            "topProjects": top_shares(proj_counts),
            "topModels": top_shares(model_counts),
        })
    };

    json!({
        "generatedAt": now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "provider": provider,
        "windows": [compute_window("24h", 24), compute_window("7d", 24 * 7)],
    })
}

/// When a turn ran (TS `turnRunSpan`): from `started_at` to `completed_at`, or
/// up to now while its state says it is still running. A turn that never started
/// or never reported an end contributes no agent work.
fn recap_turn_run_span(
    turn: &saint_sqlite::repo::StatsTurnRow,
) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let start = DateTime::parse_from_rfc3339(turn.started_at.as_deref()?)
        .ok()?
        .with_timezone(&Utc);
    match turn
        .completed_at
        .as_deref()
        .and_then(|c| DateTime::parse_from_rfc3339(c).ok())
    {
        Some(end) => Some((start, end.with_timezone(&Utc))),
        None if turn.state == "running" => Some((start, Utc::now())),
        None => None,
    }
}

fn build_recap(
    state: &Arc<AppState>,
    from: &str,
    to: &str,
    boundaries: &[String],
) -> Result<Value, RpcError> {
    let token_rows = token_rows(state, Some((from, to)))?;
    let now_str = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let raw = state
        .db
        .as_ref()
        .and_then(|db| db.lock().ok()?.query_stats_raw_data().ok())
        .unwrap_or_default();

    let project_map: HashMap<&str, &saint_sqlite::repo::StatsProjectRow> = raw
        .projects
        .iter()
        .map(|p| (p.project_id.as_str(), p))
        .collect();
    let thread_map: HashMap<&str, &saint_sqlite::repo::StatsThreadRow> = raw
        .threads
        .iter()
        .map(|t| (t.thread_id.as_str(), t))
        .collect();

    let compute_slot = |slot_from: &str, slot_to: &str| -> Value {
        let from_dt = DateTime::parse_from_rfc3339(slot_from)
            .ok()
            .map(|d| d.with_timezone(&Utc));
        let to_dt = DateTime::parse_from_rfc3339(slot_to)
            .ok()
            .map(|d| d.with_timezone(&Utc));
        let in_range = |ts: &str| -> bool {
            let Ok(dt) = DateTime::parse_from_rfc3339(ts) else {
                return false;
            };
            let u = dt.with_timezone(&Utc);
            from_dt.map_or(true, |f| u >= f) && to_dt.map_or(true, |t| u < t)
        };

        let mut counts = [0u64; 3];
        let mut cache = 0;
        for row in &token_rows {
            if in_range(&row.created_at) {
                counts[match row.origin.as_deref() {
                    Some("automation") => 1,
                    Some("agent") => 2,
                    _ => 0,
                }] += row.tokens;
                cache += row.cache;
            }
        }
        let mut prompts = 0u64;
        let mut chats: HashSet<&str> = HashSet::new();
        for p in &raw.prompts {
            if in_range(&p.created_at) {
                prompts += 1;
                chats.insert(&p.thread_id);
            }
        }
        let mut turns = 0u64;
        let mut failed_turns = 0u64;
        let mut agent_work_ms = 0u64;
        for t in &raw.turns {
            // TS turnRunSpan: work runs from startedAt to completedAt, or to now
            // while the turn is still running; only the part inside this slot counts.
            if let (Some(span), Some(f), Some(e)) = (recap_turn_run_span(t), from_dt, to_dt) {
                let ms = (span.1.min(e) - span.0.max(f)).num_milliseconds();
                if ms > 0 {
                    agent_work_ms = agent_work_ms.saturating_add(ms as u64);
                }
            }
            if in_range(&t.requested_at) {
                turns += 1;
                if t.state == "error" {
                    failed_turns += 1;
                }
            }
        }
        json!({
            "from": slot_from,
            "to": slot_to,
            "prompts": prompts,
            "chats": chats.len(),
            "turns": turns,
            "failedTurns": failed_turns,
            "agentWorkMs": agent_work_ms,
            "tokens":{"user":counts[0],"automation":counts[1],"agent":counts[2]},
            "cacheReadTokens":cache,
        })
    };

    let mut edges = Vec::with_capacity(boundaries.len() + 2);
    edges.push(from.to_string());
    edges.extend(boundaries.iter().cloned());
    edges.push(to.to_string());
    let slots: Vec<Value> = edges
        .windows(2)
        .map(|w| compute_slot(&w[0], &w[1]))
        .collect();

    let from_dt = DateTime::parse_from_rfc3339(from)
        .ok()
        .map(|d| d.with_timezone(&Utc));
    let to_dt = DateTime::parse_from_rfc3339(to)
        .ok()
        .map(|d| d.with_timezone(&Utc));
    let mut proj_agg: HashMap<String, (String, u64, HashSet<String>)> = HashMap::new();
    let mut model_agg: HashMap<(String, String), u64> = HashMap::new();
    for p in &raw.prompts {
        let Ok(dt) = DateTime::parse_from_rfc3339(&p.created_at) else {
            continue;
        };
        let u = dt.with_timezone(&Utc);
        if from_dt.is_some_and(|f| u < f) || to_dt.is_some_and(|t| u >= t) {
            continue;
        }
        if let Some(thread) = thread_map.get(p.thread_id.as_str()) {
            let (prov, model, _) =
                parse_provider_model_effort(thread.model_selection_json.as_deref());
            *model_agg.entry((prov, model)).or_insert(0) += 1;
            if let Some(proj) = project_map.get(thread.project_id.as_str()) {
                if proj.kind == "project" {
                    let e = proj_agg
                        .entry(proj.project_id.clone())
                        .or_insert_with(|| (proj.title.clone(), 0, HashSet::new()));
                    e.1 += 1;
                    e.2.insert(thread.thread_id.clone());
                }
            }
        }
    }

    let mut project_tokens = HashMap::new();
    let mut model_tokens = HashMap::new();
    for row in &token_rows {
        if let Some(id) = &row.project {
            *project_tokens.entry(id.as_str()).or_insert(0u64) += row.tokens;
            if let Some(p) = project_map.get(id.as_str()) {
                proj_agg
                    .entry(id.clone())
                    .or_insert_with(|| (p.title.clone(), 0, HashSet::new()));
            }
        }
        let key = (row.provider.clone(), row.model.clone());
        model_agg.entry(key.clone()).or_default();
        *model_tokens.entry(key).or_insert(0u64) += row.tokens;
    }
    let mut proj_vec: Vec<(String, String, u64, usize)> = proj_agg
        .into_iter()
        .map(|(id, (title, cnt, chats))| (id, title, cnt, chats.len()))
        .collect();
    proj_vec.sort_by_key(|a| std::cmp::Reverse(a.2));
    let projects: Vec<Value> = proj_vec
        .into_iter()
        .take(5)
        .map(|(id, title, cnt, chats)| {
            json!({
                "projectId": id,
                "title": title,
                "prompts": cnt,
                "chats": chats,
                "tokens": project_tokens.get(id.as_str()).copied().unwrap_or(0),
            })
        })
        .collect();

    let mut model_vec: Vec<(String, String, u64)> =
        model_agg.into_iter().map(|((p, m), c)| (p, m, c)).collect();
    model_vec.sort_by_key(|a| std::cmp::Reverse(a.2));
    let models: Vec<Value> = model_vec
        .into_iter()
        .take(5)
        .map(|(p, m, c)| {
            let tokens = model_tokens
                .remove(&(p.clone(), m.clone()))
                .unwrap_or_default();
            let prov = if is_valid_provider_kind(&p) {
                p
            } else {
                "unknown".to_string()
            };
            json!({
                "provider": prov,
                "model": m,
                "turns": c,
                "tokens": tokens,
            })
        })
        .collect();

    Ok(json!({
        "generatedAt": now_str,
        "totals": compute_slot(from, to),
        "slots": slots,
        "projects": projects,
        "models": models,
        "unavailableProviders": [],
    }))
}

/// TS `MANAGED_WORKTREE_SCAN_DEPTH`.
const MANAGED_WORKTREE_SCAN_DEPTH: usize = 6;

/// TS `findLinkedWorktreeRoots`: directories holding a `.git` file (linked worktrees),
/// searched without following symlinks.
fn find_linked_worktree_roots(
    current: &Path,
    depth: usize,
    out: &mut Vec<PathBuf>,
) -> std::io::Result<()> {
    if depth > MANAGED_WORKTREE_SCAN_DEPTH {
        return Ok(());
    }
    let entries = match std::fs::read_dir(current) {
        Ok(rd) => rd.flatten().collect::<Vec<_>>(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let is_worktree = entries
        .iter()
        .any(|e| e.file_name() == ".git" && e.file_type().is_ok_and(|t| t.is_file()));
    if is_worktree {
        // TS `fs.realpath`, shown without the Windows verbatim prefix.
        let real = std::fs::canonicalize(current).unwrap_or_else(|_| current.to_path_buf());
        out.push(saint_providers::skills_catalog::display_path(real));
        return Ok(());
    }
    for entry in entries {
        if entry
            .file_type()
            .is_ok_and(|t| t.is_dir() && !t.is_symlink())
        {
            find_linked_worktree_roots(&entry.path(), depth + 1, out)?;
        }
    }
    Ok(())
}

/// TS `parsePrimaryWorktreePath`: the first `worktree` line of the porcelain list.
fn parse_primary_worktree_path(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .find_map(|line| line.strip_prefix("worktree "))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToString::to_string)
}

/// TS `listManagedWorktrees`: linked worktrees under the managed directory with their
/// primary checkout, skipping entries git cannot resolve, sorted by path.
fn list_managed_worktrees(worktrees_dir: &Path) -> std::io::Result<Vec<Value>> {
    let mut roots = Vec::new();
    find_linked_worktree_roots(worktrees_dir, 0, &mut roots)?;
    let mut entries: Vec<(String, String)> = roots
        .into_iter()
        .filter_map(|path| {
            let out = saint_git::run_git_with_env(&path, &["worktree", "list", "--porcelain"], None);
            match out.ok().as_deref().and_then(parse_primary_worktree_path) {
                Some(root) => Some((path.to_string_lossy().into_owned(), root)),
                None => {
                    tracing::warn!(worktree = %path.display(), "managed worktree inventory skipped an invalid entry");
                    None
                }
            }
        })
        .collect();
    entries.sort();
    Ok(entries
        .into_iter()
        .map(|(path, root)| json!({ "path": path, "workspaceRoot": root }))
        .collect())
}

// ---------------------------------------------------------------------------
// External MCP integration helpers
// ---------------------------------------------------------------------------

/// TS `DEFAULT_ACTIVE_TASK_LIMIT`: active external tasks per integration.
const EXTERNAL_MCP_DEFAULT_ACTIVE_TASK_LIMIT: i64 = 2;

fn build_external_mcp_stdio(state: &AppState, integration_id: &str) -> Result<Value, RpcError> {
    let cfg = &state.config;
    let path = bridge::current_executable().map_err(|e| RpcError::new(e.to_string()))?;
    Ok(
        json!({"command":path,"args":bridge::serve_args(integration_id,&cfg.base_dir,bridge::db_path_override(&cfg.base_dir,&cfg.db_path))}),
    )
}

fn build_external_mcp_setup_command(state: &AppState, code: &str, stdio: &Value) -> String {
    let cfg = &state.config;
    let args = bridge::pair_args(
        code,
        &cfg.base_dir,
        bridge::db_path_override(&cfg.base_dir, &cfg.db_path),
    );
    bridge::shell_command(
        stdio["command"].as_str().expect("server path"),
        &args,
        cfg!(windows),
    )
}

fn format_external_mcp_integration(
    state: &AppState,
    rec: &ExternalMcpIntegrationRecord,
) -> Result<Value, RpcError> {
    let allowed: Vec<Value> = rec
        .allowed_projects
        .iter()
        .map(|p| json!({ "projectId": p.project_id, "title": p.title }))
        .collect();
    Ok(json!({
        "integrationId": rec.integration_id,
        "name": rec.name,
        "audience": rec.audience,
        "capabilities": rec.capabilities,
        "projectScope": rec.project_scope,
        "allowedProjects": allowed,
        "createdAt": rec.created_at,
        "expiresAt": rec.expires_at,
        "lastUsedAt": rec.last_used_at,
        "pairedAt": rec.paired_at,
        "revokedAt": rec.revoked_at,
        "rateLimitPerMinute": rec.rate_limit_per_minute,
        "concurrencyLimit": rec.concurrency_limit,
        "clientKind": rec.client_kind,
        "stdio": build_external_mcp_stdio(state, &rec.integration_id)?,
    }))
}

fn handle_create_external_mcp_integration(
    state: &AppState,
    payload: &Value,
) -> Result<Value, RpcError> {
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 120)
        .ok_or_else(|| {
            RpcError::with_code(
                "Integration name is required (1..120 chars).",
                "INVALID_INPUT",
            )
        })?;
    let project_scope = payload
        .get("projectScope")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "all" | "selected"))
        .unwrap_or("selected");
    let project_ids: Vec<String> = if project_scope == "all" {
        Vec::new()
    } else {
        let mut seen = HashSet::new();
        payload
            .get("projectIds")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty() && seen.insert(s.clone()))
                    .collect()
            })
            .unwrap_or_default()
    };
    let capabilities: Vec<String> = {
        let mut seen = HashSet::new();
        payload
            .get("capabilities")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty() && seen.insert(s.clone()))
                    .collect()
            })
            .unwrap_or_default()
    };
    if capabilities.is_empty() {
        return Err(RpcError::with_code(
            "Select at least one external MCP capability.",
            "INVALID_INPUT",
        ));
    }
    if capabilities.iter().any(|c| c == "tasks:create")
        && !capabilities.iter().any(|c| c == "projects:read")
    {
        return Err(RpcError::with_code(
            "tasks:create requires projects:read capability.",
            "INVALID_INPUT",
        ));
    }
    let client_kind = payload
        .get("clientKind")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "codex" | "claudeCode" | "claudeDesktop" | "other"))
        .unwrap_or("other");
    let expires_in_days = payload
        .get("expiresInDays")
        .and_then(Value::as_i64)
        .unwrap_or(90)
        .clamp(1, 365);

    let db = state
        .db
        .as_ref()
        .ok_or_else(|| RpcError::new("Database unavailable"))?;
    let guard = db
        .lock()
        .map_err(|_| RpcError::new("Database lock poisoned"))?;
    if project_scope == "selected" {
        if project_ids.is_empty() {
            return Err(RpcError::with_code(
                "Select at least one project or grant access to all projects.",
                "INVALID_INPUT",
            ));
        }
        for pid in &project_ids {
            if guard
                .get_project_json(pid)
                .map_err(|e| RpcError::new(e.to_string()))?
                .is_none()
            {
                return Err(RpcError::with_code(
                    format!("Project \"{pid}\" was not found."),
                    "NOT_FOUND",
                ));
            }
        }
    }

    let integration_id = format!("mcp_int_{}", Uuid::new_v4());
    let now = Utc::now();
    let expires_at = (now + chrono::Duration::days(expires_in_days))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let pairing_code = bridge::new_pairing_code();
    let pairing_hash = bridge::hash_external_mcp_secret(&pairing_code);
    let pairing_expires_at =
        (now + chrono::Duration::minutes(15)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);

    let record = guard
        .create_external_mcp_integration(
            &integration_id,
            name,
            client_kind,
            &capabilities,
            project_scope,
            &project_ids,
            &expires_at,
            &pairing_hash,
            &pairing_expires_at,
            60,
            EXTERNAL_MCP_DEFAULT_ACTIVE_TASK_LIMIT,
        )
        .map_err(|e| RpcError::new(e.to_string()))?;

    let integration = format_external_mcp_integration(state, &record)?;
    let stdio = &integration["stdio"];
    let setup_command = build_external_mcp_setup_command(state, &pairing_code, stdio);

    Ok(json!({
        "integration": integration,
        "pairingCode": pairing_code,
        "pairingExpiresAt": pairing_expires_at,
        "setupCommand": setup_command,
        "stdio": stdio,
    }))
}

fn handle_refresh_external_mcp_pairing(
    state: &AppState,
    payload: &Value,
) -> Result<Value, RpcError> {
    let integration_id = payload
        .get("integrationId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::with_code("integrationId is required", "INVALID_INPUT"))?;
    let db = state
        .db
        .as_ref()
        .ok_or_else(|| RpcError::new("Database unavailable"))?;
    let guard = db
        .lock()
        .map_err(|_| RpcError::new("Database lock poisoned"))?;
    let now = Utc::now();
    let now_str = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let Some(existing) = guard
        .get_external_mcp_integration_record(integration_id)
        .map_err(|e| RpcError::new(e.to_string()))?
    else {
        return Err(RpcError::with_code(
            "External MCP integration was not found.",
            "NOT_FOUND",
        ));
    };
    if existing.revoked_at.is_some()
        || existing.paired_at.is_some()
        || existing.expires_at <= now_str
    {
        return Err(RpcError::with_code(
            "Only an active, not-yet-paired integration can receive a new pairing code.",
            "CONFLICT",
        ));
    }
    let pairing_code = bridge::new_pairing_code();
    let pairing_hash = bridge::hash_external_mcp_secret(&pairing_code);
    let pairing_expires_at =
        (now + chrono::Duration::minutes(15)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let record = guard
        .refresh_external_mcp_pairing_code(integration_id, &pairing_hash, &pairing_expires_at)
        .map_err(|e| RpcError::new(e.to_string()))?
        .ok_or_else(|| {
            RpcError::with_code(
                "Only an active, not-yet-paired integration can receive a new pairing code.",
                "CONFLICT",
            )
        })?;
    let integration = format_external_mcp_integration(state, &record)?;
    let stdio = &integration["stdio"];
    let setup_command = build_external_mcp_setup_command(state, &pairing_code, stdio);
    Ok(json!({
        "integration": integration,
        "pairingCode": pairing_code,
        "pairingExpiresAt": pairing_expires_at,
        "setupCommand": setup_command,
        "stdio": stdio,
    }))
}

// ---------------------------------------------------------------------------
// Provider plugin marketplace discovery (Claude Code + Factory / Droid)
// ---------------------------------------------------------------------------

fn read_json_object(path: &Path) -> Option<serde_json::Map<String, Value>> {
    let raw = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str::<Value>(&raw).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn collect_enabled_plugins_from_files(paths: &[PathBuf]) -> HashMap<String, bool> {
    let mut enabled = HashMap::new();
    for path in paths {
        let Some(root) = read_json_object(path) else {
            continue;
        };
        if let Some(map) = root.get("enabledPlugins").and_then(Value::as_object) {
            for (k, v) in map {
                if let Some(b) = v.as_bool() {
                    enabled.insert(k.clone(), b);
                }
            }
        }
    }
    enabled
}

fn resolve_plugin_subpath(marketplace_path: &Path, source: &str) -> Option<PathBuf> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return None;
    }
    let resolved_mp =
        std::fs::canonicalize(marketplace_path).unwrap_or_else(|_| marketplace_path.to_path_buf());
    let candidate = resolved_mp.join(trimmed);
    let resolved_plugin = std::fs::canonicalize(&candidate).unwrap_or(candidate);
    if resolved_plugin == resolved_mp || !resolved_plugin.starts_with(&resolved_mp) {
        return None;
    }
    Some(resolved_plugin)
}

fn discover_provider_marketplaces(
    provider: &str,
    home_dir: &Path,
    home_override: Option<&str>,
    cwd: Option<&Path>,
) -> (Vec<Value>, Vec<Value>, &'static str) {
    let (base_dir, plugin_meta_dir, source_label) = match provider {
        "claudeAgent" => {
            let dir = home_override
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home_dir.join(".claude"));
            (dir, ".claude-plugin", "claude-plugins")
        }
        "droid" => {
            let dir = home_override
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home_dir.join(".factory"));
            (dir, ".factory-plugin", "factory-plugins")
        }
        _ => return (Vec::new(), Vec::new(), "unsupported"),
    };

    let mut settings_paths = vec![
        base_dir.join("settings.json"),
        base_dir.join("settings.local.json"),
    ];
    if let Some(c) = cwd {
        let local_dir = if provider == "droid" {
            ".factory"
        } else {
            ".claude"
        };
        settings_paths.push(c.join(local_dir).join("settings.json"));
        settings_paths.push(c.join(local_dir).join("settings.local.json"));
    }
    let enabled_map = collect_enabled_plugins_from_files(&settings_paths);

    // Installed registry (`installed_plugins.json` for Claude).
    let mut installed_ids: HashMap<String, PathBuf> = HashMap::new();
    let installed_file = base_dir.join("plugins").join("installed_plugins.json");
    if let Some(root) = read_json_object(&installed_file) {
        if let Some(plugins) = root.get("plugins").and_then(Value::as_object) {
            for (plugin_id, raw_installs) in plugins {
                if let Some(arr) = raw_installs.as_array() {
                    if let Some(install_path) = arr
                        .iter()
                        .filter_map(|e| e.get("installPath").and_then(Value::as_str))
                        .map(str::trim)
                        .find(|s| !s.is_empty())
                    {
                        installed_ids.insert(plugin_id.clone(), PathBuf::from(install_path));
                    }
                }
            }
        }
    }

    let mut marketplaces: Vec<Value> = Vec::new();
    let mut load_errors: Vec<Value> = Vec::new();
    let mut seen_marketplace_names: HashSet<String> = HashSet::new();

    // Known marketplaces registered on disk.
    let known_file = base_dir.join("plugins").join("known_marketplaces.json");
    if let Some(known) = read_json_object(&known_file) {
        let mut entries: Vec<(String, Value)> = known.into_iter().collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (mp_name, raw_reg) in entries {
            let Some(loc) = raw_reg
                .get("installLocation")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let mp_path = if Path::new(loc).is_absolute() {
                PathBuf::from(loc)
            } else {
                base_dir.join(loc)
            };
            let manifest =
                read_json_object(&mp_path.join(plugin_meta_dir).join("marketplace.json"))
                    .or_else(|| read_json_object(&mp_path.join("marketplace.json")));
            let Some(manifest) = manifest else {
                load_errors.push(json!({
                    "marketplacePath": mp_path.to_string_lossy(),
                    "message": format!("Could not read marketplace manifest in {}", mp_path.display()),
                }));
                continue;
            };
            seen_marketplace_names.insert(mp_name.clone());
            let mut plugin_descriptors = Vec::new();
            if let Some(plugins_arr) = manifest.get("plugins").and_then(Value::as_array) {
                for entry in plugins_arr {
                    let Some(name) = entry
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    let Some(source) = entry
                        .get("source")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    let Some(plugin_path) = resolve_plugin_subpath(&mp_path, source) else {
                        continue;
                    };
                    let plugin_manifest =
                        read_json_object(&plugin_path.join(plugin_meta_dir).join("plugin.json"))
                            .or_else(|| read_json_object(&plugin_path.join("plugin.json")));
                    let id = format!("{name}@{mp_name}");
                    let installed =
                        installed_ids.contains_key(&id) || enabled_map.contains_key(&id);
                    let enabled = enabled_map.get(&id).copied().unwrap_or(false);
                    let display_name = plugin_manifest
                        .as_ref()
                        .and_then(|m| m.get("name").and_then(Value::as_str))
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(name);
                    let description = plugin_manifest
                        .as_ref()
                        .and_then(|m| m.get("description").and_then(Value::as_str))
                        .or_else(|| entry.get("description").and_then(Value::as_str))
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let developer_name = plugin_manifest
                        .as_ref()
                        .and_then(|m| {
                            m.get("author")
                                .and_then(|a| a.get("name"))
                                .and_then(Value::as_str)
                        })
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let category = entry
                        .get("category")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let mut iface = json!({ "displayName": display_name });
                    if let Some(d) = description {
                        iface["shortDescription"] = Value::String(d.to_string());
                    }
                    if let Some(dev) = developer_name {
                        iface["developerName"] = Value::String(dev.to_string());
                    }
                    if let Some(cat) = category {
                        iface["category"] = Value::String(cat.to_string());
                    }
                    plugin_descriptors.push(json!({
                        "id": id,
                        "name": name,
                        "source": { "type": "local", "path": plugin_path.to_string_lossy() },
                        "installed": installed,
                        "enabled": enabled,
                        "installPolicy": if installed { "INSTALLED_BY_DEFAULT" } else { "AVAILABLE" },
                        "authPolicy": "ON_USE",
                        "interface": iface,
                    }));
                }
            }
            let display_mp = manifest
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&mp_name);
            marketplaces.push(json!({
                "name": mp_name,
                "path": mp_path.to_string_lossy(),
                "interface": { "displayName": display_mp },
                "plugins": plugin_descriptors,
            }));
        }
    }

    // Surface installed plugins whose marketplace wasn't listed in known_marketplaces.json.
    let mut orphan_by_mp: HashMap<String, Vec<Value>> = HashMap::new();
    for (plugin_id, install_path) in &installed_ids {
        let Some((name, mp_name)) = plugin_id.split_once('@') else {
            continue;
        };
        if seen_marketplace_names.contains(mp_name) || name.trim().is_empty() {
            continue;
        }
        let enabled = enabled_map.get(plugin_id).copied().unwrap_or(true);
        orphan_by_mp
            .entry(mp_name.to_string())
            .or_default()
            .push(json!({
                "id": plugin_id,
                "name": name,
                "source": { "type": "local", "path": install_path.to_string_lossy() },
                "installed": true,
                "enabled": enabled,
                "installPolicy": "INSTALLED_BY_DEFAULT",
                "authPolicy": "ON_USE",
                "interface": { "displayName": name },
            }));
    }
    let mut orphan_entries: Vec<(String, Vec<Value>)> = orphan_by_mp.into_iter().collect();
    orphan_entries.sort_by(|a, b| a.0.cmp(&b.0));
    for (mp_name, mut plugins) in orphan_entries {
        plugins.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        marketplaces.push(json!({
            "name": mp_name,
            "path": installed_file.to_string_lossy(),
            "interface": { "displayName": mp_name },
            "plugins": plugins,
        }));
    }

    (marketplaces, load_errors, source_label)
}

fn plugin_target(
    state: &AppState,
    payload: &Value,
) -> Result<(String, String, bool, Option<String>), RpcError> {
    let (provider, instance) = discovery_target(payload);
    let settings = load_settings(state);
    let profile = &settings["providerInstances"][&instance];
    let driver = if is_valid_provider_kind(&instance) || matches!(instance.as_str(), "pi" | "omp") {
        instance.as_str()
    } else {
        profile["driver"].as_str()
            .ok_or_else(|| RpcError::new(format!("Unknown provider instance '{instance}'.")))?
    };
    if driver != provider {
        return Err(RpcError::new(format!(
            "Requested provider '{provider}' does not match provider instance '{instance}' driver '{driver}'."
        )));
    }
    let enabled = provider_instance_enabled(&settings, &provider, &instance);
    let config = if profile["driver"].as_str().is_some_and(|kind| kind != provider) {
        &Value::Null
    } else {
        &profile["config"]
    };
    // Explicit instances replace client launch options. Only the default instance
    // inherits legacy settings, never another profile's marketplace.
    let mut home = [&config["homePath"], &config["configDir"], &config["profileDir"]]
        .into_iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .find(|s| !s.is_empty());
    if home.is_none() && provider == instance {
        let legacy = &settings["providers"][&provider];
        home = [&legacy["homePath"], &legacy["configDir"], &legacy["profileDir"]]
            .into_iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .find(|s| !s.is_empty());
    }
    if home.is_none() && payload.get("instanceId").is_none() {
        home = payload["homePath"].as_str();
    }
    Ok((provider, instance, enabled, home.map(str::to_owned)))
}

fn handle_list_plugins(state: &AppState, payload: &Value) -> Result<Value, RpcError> {
    let (provider, _, enabled, home) = plugin_target(state, payload)?;
    if !enabled {
        return Ok(json!({
            "marketplaces": [],
            "marketplaceLoadErrors": [],
            "remoteSyncError": Value::Null,
            "featuredPluginIds": [],
            "source": "disabled",
            "cached": false,
        }));
    }
    let cwd = payload
        .get("cwd")
        .and_then(Value::as_str)
        .map(PathBuf::from);
    let (marketplaces, load_errors, source) = discover_provider_marketplaces(
        &provider,
        &state.config.home_dir,
        home.as_deref(),
        cwd.as_deref(),
    );
    Ok(json!({
        "marketplaces": marketplaces,
        "marketplaceLoadErrors": load_errors,
        "remoteSyncError": Value::Null,
        "featuredPluginIds": [],
        "source": source,
        "cached": false,
    }))
}

fn discover_plugin_skills(plugin_root: &Path) -> Vec<Value> {
    let skills_dir = plugin_root.join("skills");
    let Ok(rd) = std::fs::read_dir(&skills_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let skill_md = entry.path().join("SKILL.md");
        let Ok(raw) = std::fs::read_to_string(&skill_md) else {
            continue;
        };
        let fallback = entry.file_name().to_string_lossy().to_string();
        let name = parse_frontmatter_field(&raw, "name")
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(fallback);
        if name.trim().is_empty() {
            continue;
        }
        let mut item = json!({
            "name": name,
            "path": skill_md.to_string_lossy(),
            "enabled": true,
            "scope": "plugin",
        });
        if let Some(desc) = parse_frontmatter_field(&raw, "description")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            item["description"] = Value::String(desc);
        }
        out.push(item);
    }
    out
}

fn discover_plugin_mcp_servers(plugin_root: &Path) -> Vec<String> {
    let Some(obj) = read_json_object(&plugin_root.join(".mcp.json")) else {
        return Vec::new();
    };
    let Some(map) = obj.get("mcpServers").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut names: Vec<String> = map
        .keys()
        .map(|k| k.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    names.sort();
    names
}

fn handle_read_plugin(state: &AppState, payload: &Value) -> Result<Value, RpcError> {
    let (provider, instance, enabled, home) = plugin_target(state, payload)?;
    if !enabled {
        return Err(RpcError::new(format!("Provider instance '{instance}' is disabled in Saint settings.")));
    }
    let marketplace_path = payload
        .get("marketplacePath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::with_code("marketplacePath is required", "INVALID_INPUT"))?;
    let plugin_name = payload
        .get("pluginName")
        .or_else(|| payload.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::with_code("pluginName is required", "INVALID_INPUT"))?;
    let cwd = payload
        .get("cwd")
        .and_then(Value::as_str)
        .map(PathBuf::from);
    let (marketplaces, _, source) = discover_provider_marketplaces(
        &provider,
        &state.config.home_dir,
        home.as_deref(),
        cwd.as_deref(),
    );

    let mp = marketplaces
        .into_iter()
        .find(|m| m["path"].as_str() == Some(marketplace_path))
        .ok_or_else(|| {
            RpcError::with_code(
                format!("Marketplace not found: {marketplace_path}"),
                "NOT_FOUND",
            )
        })?;
    let mp_name = mp["name"].as_str().unwrap_or("marketplace").to_string();
    let summary = mp["plugins"]
        .as_array()
        .and_then(|arr| arr.iter().find(|p| p["name"].as_str() == Some(plugin_name)))
        .cloned()
        .ok_or_else(|| {
            RpcError::with_code(format!("Plugin not found: {plugin_name}"), "NOT_FOUND")
        })?;
    let plugin_root = PathBuf::from(
        summary
            .pointer("/source/path")
            .and_then(Value::as_str)
            .unwrap_or(marketplace_path),
    );
    let skills = discover_plugin_skills(&plugin_root);
    let mcp_servers = discover_plugin_mcp_servers(&plugin_root);
    let mut detail = json!({
        "marketplaceName": mp_name,
        "marketplacePath": marketplace_path,
        "summary": summary,
        "skills": skills,
        "apps": [],
        "mcpServers": mcp_servers,
    });
    if let Some(desc) = detail
        .pointer("/summary/interface/shortDescription")
        .and_then(Value::as_str)
        .map(ToString::to_string)
    {
        detail["description"] = Value::String(desc);
    }
    Ok(json!({
        "plugin": detail,
        "source": source,
        "cached": false,
    }))
}

// ---------------------------------------------------------------------------
// Provider discovery (commands, agents, models, skills, composer capabilities)
// ---------------------------------------------------------------------------

/// `deriveProviderInstances(...).enabled`: an instance is off when either its own entry or,
/// for a built-in default instance, the legacy `providers.<kind>` entry says so.
pub(crate) fn provider_instance_enabled(settings: &Value, provider: &str, instance: &str) -> bool {
    let inst = settings["providerInstances"].get(instance);
    let off = |v: Option<&Value>| {
        v.and_then(|v| v.get("enabled")).and_then(Value::as_bool) == Some(false)
    };
    if off(inst) || off(inst.and_then(|i| i.get("config"))) {
        return false;
    }
    !(instance == provider && off(settings["providers"].get(provider)))
}

fn discovery_target(payload: &Value) -> (String, String) {
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("claudeAgent")
        .to_string();
    let instance = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| provider.clone());
    (provider, instance)
}

/// Composer capabilities this server actually implements, per provider. Skill mentions and
/// discovery come from the Saint skills catalog for every provider (as in TS). Native slash
/// commands and runtime models are only claimed where live discovery exists; thread
/// compaction is not advertised without a verified live provider.
fn composer_capabilities(provider: &str, enabled: bool) -> Value {
    let on = |flag: bool| enabled && flag;
    json!({
        "provider": provider,
        "supportsSkillMentions": on(true),
        "supportsSkillDiscovery": on(true),
        "supportsNativeSlashCommandDiscovery": on(provider == "claudeAgent"),
        "supportsPluginMentions": on(provider == "droid"),
        "supportsPluginDiscovery": on(matches!(provider, "claudeAgent" | "droid")),
        "supportsRuntimeModelList": on(matches!(provider, "codex" | "claudeAgent" | "antigravity")),
        "supportsThreadCompaction": false,
        "supportsThreadImport": on(provider == "claudeAgent"),
    })
}

const CLAUDE_PROBE_TTL: std::time::Duration = std::time::Duration::from_secs(10 * 60);
const CLAUDE_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);

type ClaudeProbeCache = HashMap<String, (std::time::Instant, Value)>;

fn claude_probe_cache() -> &'static tokio::sync::Mutex<ClaudeProbeCache> {
    static CACHE: std::sync::OnceLock<tokio::sync::Mutex<ClaudeProbeCache>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| tokio::sync::Mutex::new(HashMap::new()))
}

/// Runs (or reuses) the Claude `initialize` handshake for one instance/cwd. Probes are
/// serialized: one temporary Claude process at a time, like the TS discovery queue.
/// Returns `(initialize response, cached)`.
async fn claude_initialize(
    state: &Arc<AppState>,
    instance: &str,
    cwd: &Path,
    force: bool,
) -> Result<(Value, bool), String> {
    let settings = load_settings(state);
    let home_dir = state.config.home_dir.clone();
    let Some((bin, _)) =
        super::orchestration::resolve_configured_binary(state, "claudeAgent", instance)
    else {
        return Err("Claude CLI is not installed on this host.".to_string());
    };
    let instance_env = settings
        .pointer(&format!("/providerInstances/{instance}/config/environment"))
        .and_then(Value::as_object)
        .cloned();
    let config_dir = settings
        .pointer(&format!("/providerInstances/{instance}/config/homePath"))
        .or_else(|| settings.pointer(&format!("/providerInstances/{instance}/config/configDir")))
        .or_else(|| settings.pointer("/providers/claudeAgent/homePath"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|hp| match hp.strip_prefix("~/") {
            Some(rest) => home_dir.join(rest),
            None => PathBuf::from(hp),
        });
    let enable_artifacts = settings
        .pointer("/providers/claudeAgent/enableArtifacts")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let key = json!([
        instance,
        bin.to_string_lossy(),
        config_dir.as_ref().map(|p| p.to_string_lossy().to_string()),
        instance_env,
        cwd.to_string_lossy(),
        enable_artifacts,
    ])
    .to_string();

    let mut cache = claude_probe_cache().lock().await;
    if !force {
        if let Some((at, value)) = cache.get(&key) {
            if at.elapsed() < CLAUDE_PROBE_TTL {
                return Ok((value.clone(), true));
            }
        }
    }
    let mut cmd = crate::provider_runtime::build_spawn_command(&bin);
    cmd.env_remove("CLAUDECODE")
        .args(saint_providers::claude_discovery::PROBE_ARGS);
    // Chat sessions register Saint's subagents; discovery lists what a session will have.
    if let Some(path) = crate::harness_policy::content_file(
        "json",
        &crate::harness_policy::claude_subagents().to_string(),
    ) {
        cmd.arg("--agents").arg(path);
    }
    if cwd.is_dir() {
        cmd.current_dir(cwd);
    }
    if let Some(env) = &instance_env {
        for (k, v) in env {
            if let Some(v) = v.as_str().filter(|v| !v.is_empty()) {
                cmd.env(k, v);
            }
        }
    }
    if let Some(dir) = &config_dir {
        cmd.env("CLAUDE_CONFIG_DIR", dir);
    }
    crate::provider_runtime::apply_claude_process_env(
        &mut cmd,
        &home_dir,
        config_dir.as_deref(),
        instance_env.as_ref(),
        enable_artifacts,
    );
    let mut value =
        saint_providers::claude_discovery::run_initialize_probe(cmd, CLAUDE_PROBE_TIMEOUT).await?;
    if let Some(obj) = value.as_object_mut() {
        obj.insert("__saintArtifactsEnabled".into(), json!(enable_artifacts));
    }
    cache.insert(key, (std::time::Instant::now(), value.clone()));
    if cache.len() > 32 {
        cache.retain(|_, (at, _)| at.elapsed() < CLAUDE_PROBE_TTL);
    }
    Ok((value, false))
}

fn payload_cwd(state: &AppState, payload: &Value) -> PathBuf {
    payload
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| state.config.cwd.clone())
}

fn payload_force(payload: &Value) -> bool {
    payload.get("forceReload").and_then(Value::as_bool) == Some(true)
        || payload.get("refresh").and_then(Value::as_str) == Some("now")
        || payload.get("refresh").and_then(Value::as_bool) == Some(true)
}

fn unavailable_list(field: &str, source: &str) -> Value {
    json!({ field: [], "source": source, "cached": false })
}

async fn handle_list_commands(state: &Arc<AppState>, payload: &Value) -> Result<Value, RpcError> {
    let (provider, instance) = discovery_target(payload);
    if !provider_instance_enabled(&load_settings(state), &provider, &instance) {
        return Ok(unavailable_list("commands", "disabled"));
    }
    if provider != "claudeAgent" {
        return Ok(unavailable_list("commands", "unsupported"));
    }
    let cwd = payload_cwd(state, payload);
    let (init, cached) = claude_initialize(state, &instance, &cwd, payload_force(payload))
        .await
        .map_err(RpcError::new)?;
    let commands = init["commands"].as_array().cloned().unwrap_or_default();
    let enabled = init["__saintArtifactsEnabled"].as_bool().unwrap_or(false);
    let artifacts = saint_providers::claude_discovery::resolve_artifacts_state(enabled, &commands);
    let mut result =
        saint_providers::claude_discovery::map_supported_commands(&commands, artifacts);
    result["cached"] = json!(cached);
    Ok(result)
}

async fn handle_list_agents(state: &Arc<AppState>, payload: &Value) -> Result<Value, RpcError> {
    let (provider, instance) = discovery_target(payload);
    if !provider_instance_enabled(&load_settings(state), &provider, &instance) {
        return Ok(unavailable_list("agents", "disabled"));
    }
    if provider != "claudeAgent" {
        return Ok(unavailable_list("agents", "unsupported"));
    }
    let cwd = payload_cwd(state, payload);
    let (init, cached) = claude_initialize(state, &instance, &cwd, payload_force(payload))
        .await
        .map_err(RpcError::new)?;
    let agents = init["agents"].as_array().cloned().unwrap_or_default();
    Ok(json!({
        "agents": saint_providers::claude_discovery::map_agents(&agents),
        "source": "sdk",
        "cached": cached,
    }))
}

async fn handle_list_claude_models(
    state: &Arc<AppState>,
    payload: &Value,
    instance: &str,
) -> Result<Value, RpcError> {
    let cwd = payload_cwd(state, payload);
    let (init, cached) = claude_initialize(state, instance, &cwd, payload_force(payload))
        .await
        .map_err(RpcError::new)?;
    let models = init["models"].as_array().cloned().unwrap_or_default();
    Ok(json!({
        "models": saint_providers::claude_discovery::map_claude_models(&models),
        "source": "sdk",
        "cached": cached,
    }))
}

fn disabled_skill_names(settings: &Value) -> Vec<String> {
    settings
        .pointer("/skills/disabled")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

async fn handle_list_skills(
    state: &Arc<AppState>,
    payload: &Value,
    catalog: bool,
) -> Result<Value, RpcError> {
    let settings = load_settings(state);
    let (provider, instance) = discovery_target(payload);
    let cwd = payload
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let agent_dir = payload
        .get("agentDir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    if !catalog && !provider_instance_enabled(&settings, &provider, &instance) {
        return Ok(unavailable_list("skills", "disabled"));
    }
    let force = payload_force(payload);
    let home = state.config.home_dir.clone();
    let base = state.config.base_dir.clone();
    let provider_for_scan = (!catalog).then(|| provider.clone());
    let scan = tokio::task::spawn_blocking(move || {
        saint_providers::skills_catalog::discover_skills_catalog(
            &saint_providers::skills_catalog::SkillsCatalogInput {
                cwd: cwd.as_deref(),
                home_dir: &home,
                host_home_dir: &home,
                saint_base_dir: &base,
                provider: provider_for_scan.as_deref(),
                include_duplicate_origins: catalog,
                force_reload: force,
                agent_dir: agent_dir.as_deref(),
            },
        )
    })
    .await
    .map_err(|e| RpcError::new(format!("Skills discovery failed: {e}")))?;
    if catalog {
        let dir = saint_providers::skills_catalog::ensure_saint_skills_dir(&state.config.base_dir);
        return Ok(json!({ "skills": scan, "saintSkillsDir": dir.to_string_lossy() }));
    }
    let skills = saint_providers::skills_catalog::filter_disabled_skills(
        scan,
        &disabled_skill_names(&settings),
    );
    // Claude has no native skill listing (TS reports "unsupported"); others serve the catalog.
    let source = if provider == "claudeAgent" {
        "unsupported+saint.catalog"
    } else {
        "saint.catalog"
    };
    Ok(json!({ "skills": skills, "source": source, "cached": false }))
}

/// Node's `process.platform` name for this OS, which the old server reported.
fn node_platform() -> &'static str {
    match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    }
}

fn cwd_base_name(state: &AppState) -> Option<String> {
    state
        .config
        .cwd
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string)
}

/// The machine's host name (TypeScript `os.hostname()`), read once.
fn host_name() -> Option<&'static str> {
    static HOST: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    HOST.get_or_init(|| {
        let trimmed = |v: String| Some(v.trim().to_string()).filter(|v| !v.is_empty());
        std::env::var("COMPUTERNAME")
            .ok()
            .and_then(trimmed)
            .or_else(|| {
                std::fs::read_to_string("/etc/hostname")
                    .ok()
                    .and_then(trimmed)
            })
            .or_else(|| std::env::var("HOSTNAME").ok().and_then(trimmed))
            .or_else(|| {
                if cfg!(windows) {
                    return None;
                }
                std::process::Command::new("hostname")
                    .output()
                    .ok()
                    .filter(|out| out.status.success())
                    .and_then(|out| trimmed(String::from_utf8_lossy(&out.stdout).into_owned()))
            })
    })
    .as_deref()
}

/// TypeScript `resolveServerEnvironmentLabel`: host name, else the folder the server runs in.
fn server_environment_label(state: &AppState) -> String {
    host_name()
        .map(str::to_string)
        .or_else(|| cwd_base_name(state).filter(|name| !name.trim().is_empty()))
        .unwrap_or_else(|| "Saint".to_string())
}

/// TypeScript `deriveInitials`: first letters of the first two words, else the first two
/// characters.
fn derive_initials(name: &str) -> String {
    let parts: Vec<&str> = name
        .split(|c: char| c.is_whitespace() || matches!(c, '.' | '_' | '-'))
        .filter(|part| !part.is_empty())
        .collect();
    let initials: String = if parts.len() >= 2 {
        parts[..2]
            .iter()
            .filter_map(|part| part.chars().next())
            .collect()
    } else {
        parts
            .first()
            .copied()
            .unwrap_or(name)
            .chars()
            .take(2)
            .collect()
    };
    let initials = initials.to_uppercase();
    if initials.is_empty() {
        "SY".to_string()
    } else {
        initials
    }
}

#[cfg(test)]
pub(crate) mod tests {
    #[test]
    fn profile_handles_match_legacy_slug_rules() {
        assert_eq!(super::profile_handle("Test-User_42"), "@testuser_42");
        assert_eq!(super::profile_handle("..."), "@saint");
    }

    #[test]
    fn codex_catalog_and_turn_use_the_same_account() {
        let settings = serde_json::json!({"providers":{"codex":{
            "homePath":"base", "selectedAccountId":"work",
            "accounts":[{"id":"work","homePath":"work-home"}]
        }}});
        for instance in ["codex", "codex_work"] {
            assert_eq!(
                super::codex_home(&settings, instance).unwrap(),
                Some("work-home".into())
            );
        }
        assert!(super::codex_home(&settings, "codex_missing").is_err());
    }

    #[test]
    fn codex_catalog_uses_live_capabilities() {
        let models = super::codex_models(&[
            serde_json::json!({"id":"new","displayName":"New","supportedReasoningEfforts":[{"reasoningEffort":"high"},"high"],"defaultReasoningEffort":"high","additionalSpeedTiers":["fast"]}),
            serde_json::json!({"id":"new"}),
            serde_json::json!({"id":"private","hidden":true}),
        ]);
        assert_eq!(
            models,
            vec![
                serde_json::json!({"slug":"new","name":"New","supportedReasoningEfforts":[{"value":"high"}],"defaultReasoningEffort":"high","supportsFastMode":true})
            ]
        );
    }

    use super::*;

    /// AppState whose settings, database and worktrees live in a fresh temp directory, so
    /// tests never touch the real ~/.saint settings.
    pub(crate) fn isolated_state() -> (Arc<AppState>, PathBuf) {
        let tmp = std::env::temp_dir().join(format!("saint-sp-test-{}", Uuid::new_v4()));
        let mut cfg = crate::config::ServerConfig::from_env_and_args();
        cfg.home_dir = tmp.clone();
        cfg.base_dir = tmp.join("saint-home");
        cfg.state_dir = cfg.base_dir.join("userdata");
        cfg.db_path = cfg.state_dir.join("state.sqlite");
        cfg.settings_path = cfg.state_dir.join("settings.json");
        cfg.keybindings_path = cfg.state_dir.join("keybindings.json");
        cfg.attachments_dir = cfg.state_dir.join("attachments");
        cfg.worktrees_dir = cfg.base_dir.join("worktrees");
        cfg.logs_dir = cfg.state_dir.join("logs");
        cfg.upstream_url = None;
        (Arc::new(AppState::from_config(cfg)), tmp)
    }

    #[tokio::test]
    async fn economy_checks_memory_stalls_and_counts_each_live_seat_once() {
        let settings = default_economy_settings();
        for (used, stall, level) in [
            (84, 9.9, "ok"),
            (85, 0.0, "warn"),
            (95, 0.0, "critical"),
            (10, 10.0, "warn"),
            (10, 40.0, "critical"),
        ] {
            let (actual, wait) = economy_admission(&settings, (100, used, Some(stall)), 0);
            assert_eq!(actual, level);
            assert_eq!(wait.is_some(), level != "ok");
        }
        let (state, tmp) = isolated_state();
        let mut state = (*state).clone();
        state.test_host_memory = Some((100, 20, None));
        let state = Arc::new(state);
        let (tx, _rx) = mpsc::channel(8);
        let update = |payload| {
            handle(
                state.clone(),
                "economy.update",
                payload,
                "economy".to_string(),
                tx.clone(),
            )
        };
        assert!(matches!(
            update(json!({"warnUsedPct":99,"criticalUsedPct":90})).await,
            RpcOutcome::Unary(Err(_))
        ));
        assert!(matches!(
            update(json!({"seatCap":1})).await,
            RpcOutcome::Unary(Ok(_))
        ));
        let (cancel, _) = tokio::sync::oneshot::channel();
        state
            .turn_runtime
            .register_active_turn(&state, "a", "turn", cancel, None)
            .await;
        state
            .active_turn_cancels
            .lock()
            .await
            .insert("a".into(), tokio::sync::oneshot::channel().0);
        let status = build_economy_status(&state).await.unwrap();
        assert_eq!(status["seatsUsed"], 1);
        assert_eq!(
            status["admission"],
            "All 1 agent seats are in use; this step starts when one frees up."
        );
        assert_eq!(
            flow_admission(&state, (100, 20, None))
                .await
                .unwrap()
                .as_deref(),
            status["admission"].as_str()
        );
        state.active_turn_cancels.lock().await.clear();
        state
            .turn_runtime
            .finish_active_turn(&state, "a", "turn")
            .await;
        assert!(flow_admission(&state, (100, 20, None))
            .await
            .unwrap()
            .is_none());
        assert!(matches!(
            update(json!({"seatCap":0})).await,
            RpcOutcome::Unary(Ok(_))
        ));
        assert!(flow_admission(&state, (100, 20, None))
            .await
            .unwrap()
            .is_some());
        assert!(matches!(
            update(json!({"seatCap":null})).await,
            RpcOutcome::Unary(Ok(_))
        ));
        assert!(flow_admission(&state, (100, 20, None))
            .await
            .unwrap()
            .is_none());
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[tokio::test]
    async fn keybinding_update_preserves_issues_without_probing_providers() {
        let (state, tmp) = isolated_state();
        let mut events = state.events.config.subscribe();
        std::fs::write(
            &state.config.keybindings_path,
            r#"[{"key":"a+b","command":"diff.toggle"}]"#,
        )
        .unwrap();
        let snapshot = state.keybindings.snapshot();
        publish_keybindings_changed(&state, &snapshot);
        let event = events.try_recv().unwrap();
        assert_eq!(event["type"], "configUpdated");
        assert_eq!(event["payload"]["issues"], snapshot.issues_json());
        assert_eq!(
            event["payload"]["issues"][0]["kind"],
            "keybindings.invalid-entry"
        );
        assert_eq!(event["payload"]["providers"], json!([]));
        assert!(state.provider_statuses_cache.read().unwrap().is_none());
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[tokio::test]
    async fn config_and_settings_streams_receive_the_same_redacted_update() {
        let (state, tmp) = isolated_state();
        let mut config = state.events.config.subscribe();
        let mut settings = state.events.settings.subscribe();
        let mut initial = load_settings(&state);
        initial["providers"]["opencode"]["serverPassword"] = json!("test-only");
        save_settings(&state, &initial).unwrap();
        let (tx, _rx) = mpsc::channel(1);
        let result = handle(
            state.clone(),
            "server.updateSettings",
            json!({"keepAwakeMode":"off"}),
            "settings".into(),
            tx,
        )
        .await;
        let RpcOutcome::Unary(Ok(view)) = result else {
            panic!("settings update failed")
        };
        assert!(view.pointer("/providers/opencode/serverPassword").is_none());
        assert_eq!(
            view["providers"]["opencode"]["serverPasswordConfigured"],
            true
        );
        assert_eq!(settings.try_recv().unwrap(), json!({"settings":view}));
        assert_eq!(
            config.try_recv().unwrap(),
            json!({"type":"settingsUpdated","payload":{"settings":view}})
        );
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[tokio::test]
    async fn provider_toggle_reports_failed_save_without_publishing_settings() {
        let (state, tmp) = isolated_state();
        let mut config = state.events.config.subscribe();
        let mut settings = state.events.settings.subscribe();
        let (tx, _rx) = mpsc::channel(1);
        let blocked = state.config.settings_path.with_extension("json.tmp");
        std::fs::create_dir_all(&blocked).unwrap();
        let result = handle(
            state.clone(),
            "server.updateProvider",
            json!({"provider":"codex","enabled":false}),
            "toggle".into(),
            tx,
        )
        .await;
        assert!(matches!(result, RpcOutcome::Unary(Err(_))));
        assert!(config.try_recv().is_err());
        assert!(settings.try_recv().is_err());
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn heatmap_spans_274_days_with_rank_intensity() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 12, 19).unwrap();
        let mut counts = BTreeMap::new();
        counts.insert(today, 1000u64);
        counts.insert(today - chrono::Duration::days(1), 1);
        counts.insert(today - chrono::Duration::days(2), 2);
        counts.insert(today - chrono::Duration::days(3), 3);
        counts.insert(today - chrono::Duration::days(400), 50);
        let heatmap = build_heatmap(&counts, today);
        assert_eq!(heatmap.len(), 274);
        assert_eq!(heatmap.last().unwrap()["day"], "2026-12-19");
        assert_eq!(heatmap.last().unwrap()["weekday"], 6);
        let level = |days_ago: usize| heatmap[273 - days_ago]["intensity"].as_u64().unwrap();
        // Ranked, not percent-of-max: the spike does not flatten the others to level 1.
        assert_eq!((level(0), level(3), level(2), level(1)), (4, 3, 2, 1));
        assert_eq!(level(10), 0);
        assert!(build_heatmap(&BTreeMap::new(), today)
            .iter()
            .all(|c| c["intensity"] == 0));
    }

    #[test]
    fn peak_hour_label_matches_ts_format() {
        assert_eq!(peak_hour_label(0), "12 AM · Late-Night Dev Arc");
        assert_eq!(peak_hour_label(7), "7 AM · Early Bird Arc");
        assert_eq!(peak_hour_label(12), "12 PM · Afternoon Arc");
        assert_eq!(peak_hour_label(22), "10 PM · Night Owl Arc");
    }

    #[test]
    fn composer_capabilities_follow_provider_and_enabled_state() {
        let claude = composer_capabilities("claudeAgent", true);
        assert_eq!(claude["supportsSkillMentions"], true);
        assert_eq!(claude["supportsNativeSlashCommandDiscovery"], true);
        assert_eq!(claude["supportsPluginMentions"], false);
        assert_eq!(claude["supportsRuntimeModelList"], true);
        assert_eq!(claude["supportsThreadCompaction"], false);
        assert_eq!(claude["supportsThreadImport"], true);
        let droid = composer_capabilities("droid", true);
        assert_eq!(droid["supportsPluginMentions"], true);
        assert_eq!(droid["supportsNativeSlashCommandDiscovery"], false);
        let off = composer_capabilities("claudeAgent", false);
        assert!(off
            .as_object()
            .unwrap()
            .iter()
            .filter(|(k, _)| k.starts_with("supports"))
            .all(|(_, v)| v == false));
    }

    #[test]
    fn provider_instance_enabled_reads_instance_and_legacy_flags() {
        let settings = json!({
            "providers": { "cursor": { "enabled": false } },
            "providerInstances": { "claude_work": { "enabled": false } },
        });
        assert!(!provider_instance_enabled(&settings, "cursor", "cursor"));
        assert!(!provider_instance_enabled(
            &settings,
            "claudeAgent",
            "claude_work"
        ));
        assert!(provider_instance_enabled(
            &settings,
            "claudeAgent",
            "claudeAgent"
        ));
    }

    #[tokio::test]
    async fn discovery_reports_disabled_and_unsupported_sources() {
        let (state, tmp) = isolated_state();
        assert!(state.config.settings_path.starts_with(&tmp));
        let mut settings = load_settings(&state);
        settings["providers"]["cursor"] = json!({ "enabled": false });
        save_settings(&state, &settings).unwrap();
        let commands = handle_list_commands(&state, &json!({ "provider": "cursor" }))
            .await
            .unwrap();
        assert_eq!(
            commands,
            json!({ "commands": [], "source": "disabled", "cached": false })
        );
        let agents = handle_list_agents(&state, &json!({ "provider": "codex" }))
            .await
            .unwrap();
        assert_eq!(
            agents,
            json!({ "agents": [], "source": "unsupported", "cached": false })
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn managed_worktrees_report_primary_checkout() {
        let tmp = std::env::temp_dir().join(format!("saint-wt-test-{}", Uuid::new_v4()));
        let repo = tmp.join("repo");
        let worktrees = tmp.join("worktrees");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(worktrees.join("not-a-worktree").join("deep")).unwrap();
        let git = |cwd: &Path, args: &[&str]| {
            saint_git::run_git_with_env(cwd, args, None).expect("git");
        };
        git(&repo, &["init", "-q"]);
        git(
            &repo,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        let linked = worktrees.join("proj").join("flow-1");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                &linked.to_string_lossy(),
            ],
        );

        let listed = list_managed_worktrees(&worktrees).unwrap();
        assert_eq!(listed.len(), 1, "{listed:?}");
        let norm = |p: &str| p.replace('\\', "/").to_lowercase();
        let path = listed[0]["path"].as_str().unwrap();
        assert!(!path.starts_with(r"\\?\"));
        assert!(norm(path).ends_with("worktrees/proj/flow-1"));
        let root = norm(listed[0]["workspaceRoot"].as_str().unwrap());
        assert!(root.ends_with("/repo"), "{root}");
        assert!(list_managed_worktrees(&tmp.join("missing"))
            .unwrap()
            .is_empty());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn read_thread_diagnostics_defaults_to_summary_and_validates_options() {
        let state = Arc::new(AppState::with_db(None, None));
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            for (i, text) in ["first secret text", "second secret text"]
                .iter()
                .enumerate()
            {
                db.append_orchestration_event(&saint_sqlite::NewOrchestrationEvent {
                    event_id: format!("ev-{i}"),
                    aggregate_kind: "thread".into(),
                    stream_id: "thread-diag".into(),
                    stream_version: i as i64,
                    event_type: "thread.message-sent".into(),
                    occurred_at: "2026-12-19T00:00:00.000Z".into(),
                    command_id: None,
                    causation_event_id: None,
                    correlation_id: None,
                    actor_kind: "client".into(),
                    payload_json: json!({
                        "threadId": "thread-diag",
                        "turnId": "turn-1",
                        "message": { "messageId": format!("m-{i}"), "role": "user", "text": text,
                                     "authorization": "Bearer sk-abcdefghijklmnopqrstuvwxyz" },
                    })
                    .to_string(),
                    metadata_json: "{}".into(),
                })
                .unwrap();
            }
        }
        let (tx, _rx) = mpsc::channel(4);
        let call = |payload: Value| {
            let state = state.clone();
            let tx = tx.clone();
            async move {
                match handle(
                    state,
                    "server.readThreadDiagnostics",
                    payload,
                    "r".into(),
                    tx,
                )
                .await
                {
                    RpcOutcome::Unary(res) => res,
                    RpcOutcome::Stream(_) => panic!("expected unary"),
                }
            }
        };

        let summary = call(json!({ "threadId": "thread-diag" })).await.unwrap();
        let events = summary["events"].as_array().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["eventId"], "ev-0", "oldest first");
        assert_eq!(events[0]["payload"]["turnId"], "turn-1");
        assert_eq!(events[0]["payload"]["message"]["textChars"], 17);
        assert!(!summary.to_string().contains("secret text"));

        let full = call(json!({ "threadId": "thread-diag", "payloadMode": "full", "limit": 100 }))
            .await
            .unwrap();
        assert_eq!(full["requestedLimit"], 100);
        assert_eq!(full["appliedLimit"], 25);
        assert!(full.to_string().contains("second secret text"));
        assert!(!full.to_string().contains("sk-abcdefghijklmnopqrstuvwxyz"));

        let none = call(json!({ "threadId": "thread-diag", "payloadMode": "none" }))
            .await
            .unwrap();
        assert!(none["events"][0].get("payload").is_none_or(Value::is_null));

        for bad in [
            json!({ "threadId": "thread-diag", "turnId": "turn-1" }),
            json!({ "threadId": "thread-diag", "source": "runtime", "payloadMode": "full" }),
            json!({ "threadId": "thread-diag", "payloadMode": "raw" }),
        ] {
            let err = call(bad).await.unwrap_err();
            assert_eq!(err.code.as_deref(), Some("INVALID_INPUT"));
        }
    }

    #[test]
    fn discovers_and_reads_claude_plugin_marketplaces() {
        let tmp = std::env::temp_dir().join(format!("saint-plugin-test-{}", Uuid::new_v4()));
        let claude_home = tmp.join(".claude");
        let mp_root = tmp.join("my-marketplace");
        let plugin_dir = mp_root.join("plugins").join("lint-helper");
        std::fs::create_dir_all(claude_home.join("plugins")).unwrap();
        std::fs::create_dir_all(mp_root.join(".claude-plugin")).unwrap();
        std::fs::create_dir_all(plugin_dir.join(".claude-plugin")).unwrap();
        std::fs::create_dir_all(plugin_dir.join("skills").join("check")).unwrap();

        std::fs::write(
            claude_home.join("plugins").join("known_marketplaces.json"),
            json!({ "acme": { "installLocation": mp_root.to_string_lossy() } }).to_string(),
        )
        .unwrap();
        std::fs::write(
            claude_home.join("settings.json"),
            json!({ "enabledPlugins": { "lint-helper@acme": true } }).to_string(),
        )
        .unwrap();
        std::fs::write(
            mp_root.join(".claude-plugin").join("marketplace.json"),
            json!({
                "name": "Acme Marketplace",
                "plugins": [
                    {
                        "name": "lint-helper",
                        "description": "Lint assistant",
                        "source": "plugins/lint-helper",
                        "category": "quality"
                    }
                ]
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            plugin_dir.join(".claude-plugin").join("plugin.json"),
            json!({ "name": "Lint Helper", "author": { "name": "Acme" } }).to_string(),
        )
        .unwrap();
        std::fs::write(
            plugin_dir.join("skills").join("check").join("SKILL.md"),
            "---\nname: check\ndescription: Run checks\n---\n# Check\n",
        )
        .unwrap();
        std::fs::write(
            plugin_dir.join(".mcp.json"),
            json!({ "mcpServers": { "linter": { "command": "lint-mcp" } } }).to_string(),
        )
        .unwrap();

        let (marketplaces, errors, source) =
            discover_provider_marketplaces("claudeAgent", &tmp, None, None);
        assert_eq!(source, "claude-plugins");
        assert!(errors.is_empty());
        assert_eq!(marketplaces.len(), 1);
        assert_eq!(marketplaces[0]["name"], "acme");
        assert_eq!(marketplaces[0]["plugins"][0]["id"], "lint-helper@acme");
        assert_eq!(marketplaces[0]["plugins"][0]["enabled"], true);

        let mut cfg = crate::config::ServerConfig::from_env_and_args();
        cfg.home_dir = tmp.clone();
        cfg.base_dir = tmp.join("saint-home");
        cfg.state_dir = cfg.base_dir.join("userdata");
        cfg.db_path = cfg.state_dir.join("state.sqlite");
        cfg.settings_path = cfg.state_dir.join("settings.json");
        let state = AppState::from_config(cfg);

        let read = handle_read_plugin(
            &state,
            &json!({
                "provider": "claudeAgent",
                "marketplacePath": mp_root.to_string_lossy(),
                "pluginName": "lint-helper",
            }),
        )
        .expect("read plugin");
        assert_eq!(read["plugin"]["marketplaceName"], "acme");
        assert_eq!(read["plugin"]["skills"].as_array().unwrap().len(), 1);
        assert_eq!(read["plugin"]["mcpServers"][0], "linter");

        *state.settings_cache.write().unwrap() = Some(json!({
            "providerInstances": {
                "work": {"driver":"claudeAgent","config":{"configDir":claude_home}},
                "disabled": {"driver":"claudeAgent","enabled":false},
                "other": {"driver":"droid"}
            }
        }));
        let mut input = json!({
            "provider":"claudeAgent","instanceId":"work","homePath":tmp.join("wrong"),
            "marketplacePath":mp_root,"pluginName":"lint-helper"
        });
        assert_eq!(handle_list_plugins(&state, &input).unwrap()["marketplaces"][0]["name"], "acme");
        assert_eq!(handle_read_plugin(&state, &input).unwrap()["plugin"], read["plugin"]);
        input["instanceId"] = json!("disabled");
        assert_eq!(handle_list_plugins(&state, &input).unwrap()["source"], "disabled");
        assert!(handle_read_plugin(&state, &input).unwrap_err().message.contains("disabled"));
        for invalid in ["missing", "other", "codex"] {
            input["instanceId"] = json!(invalid);
            assert!(handle_list_plugins(&state, &input).is_err());
            assert!(handle_read_plugin(&state, &input).is_err());
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn external_mcp_create_list_refresh_and_revoke_flow() {
        let state = AppState::with_db(None, None);
        let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            db.upsert_project(
                "proj-mcp", "project", "Demo", "/tmp", None, "[]", false, None, &now, &now,
            )
            .expect("seed project");
        }
        let created = handle_create_external_mcp_integration(
            &state,
            &json!({
                "name": "Local Codex",
                "projectScope": "selected",
                "projectIds": ["proj-mcp"],
                "capabilities": ["projects:read", "tasks:create"],
                "clientKind": "codex",
            }),
        )
        .expect("create");
        let id = created["integration"]["integrationId"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(created["integration"]["audience"], "saint.external-mcp");
        assert!(created["pairingCode"]
            .as_str()
            .unwrap()
            .starts_with("syn_pair_v1_"));
        assert!(created["setupCommand"].as_str().unwrap().contains("pair"));

        let refreshed =
            handle_refresh_external_mcp_pairing(&state, &json!({ "integrationId": id }))
                .expect("refresh");
        assert_ne!(refreshed["pairingCode"], created["pairingCode"]);

        let revoked = state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .revoke_external_mcp_integration(&id)
            .expect("revoke");
        assert!(revoked);
        assert!(
            handle_refresh_external_mcp_pairing(&state, &json!({ "integrationId": id })).is_err()
        );
    }
}
