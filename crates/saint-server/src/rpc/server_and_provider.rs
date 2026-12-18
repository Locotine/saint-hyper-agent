//! Native RPC handlers for `server.*`, `provider.*`, `stats.*`, `studio.*`,
//! `economy.*`, `editor.*`, `uiSync.*`, `device.*`, and `computer.*`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Datelike, Timelike, Utc};
use saint_providers::generic_cli::{
    all_provider_statuses_with_instances, default_models_for_provider,
    default_providers_settings_json,
};
use saint_sqlite::repo_features::ExternalMcpIntegrationRecord;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::{
    AppState,
    keybindings::{
        KEYBINDING_INVALID_RULE_DETAIL, KeybindingEdit, KeybindingsState, KeybindingsWriteError,
        decode_keybinding_rule, default_resolved_keybindings,
    },
    rpc::{spawn_broadcast_stream, spawn_snapshot_broadcast_stream},
    rpc_ws::{RpcError, RpcOutcome, encode_chunk},
};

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
            "provider": "codex",
            "model": "gpt-5.4-mini",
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
    settings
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
    }
    if let Ok(mut guard) = state.provider_statuses_cache.write() {
        *guard = None;
    }
    Ok(())
}

pub fn cached_provider_statuses(state: &AppState, force_refresh: bool) -> Value {
    const TTL: std::time::Duration = std::time::Duration::from_secs(60);
    if !force_refresh {
        if let Ok(guard) = state.provider_statuses_cache.read() {
            if let Some((at, ref val)) = *guard {
                if at.elapsed() < TTL {
                    return val.clone();
                }
            }
        }
    }
    let settings = load_settings(state);
    let now = Utc::now().to_rfc3339();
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

/// Tells config subscribers the keybindings changed; clients refetch `server.getConfig`.
pub fn publish_keybindings_changed(state: &AppState, snapshot: &KeybindingsState) {
    let providers = cached_provider_statuses(state, false);
    let _ = state.events.config.send(json!({
        "type": "configUpdated",
        "payload": { "issues": snapshot.issues_json(), "providers": providers },
    }));
}

fn keybindings_write_error(error: &KeybindingsWriteError) -> RpcError {
    RpcError::with_code(error.message(), error.code())
}

fn keybinding_result(state: &AppState, result: Result<KeybindingsState, KeybindingsWriteError>) -> RpcOutcome {
    match result {
        Ok(snapshot) => {
            publish_keybindings_changed(state, &snapshot);
            RpcOutcome::Unary(Ok(json!({
                "keybindings": snapshot.keybindings_json(),
                "issues": snapshot.issues_json(),
            })))
        }
        Err(error) => RpcOutcome::Unary(Err(keybindings_write_error(&error))),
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

fn build_keep_awake_state(settings: &Value) -> Value {
    let mode = settings
        .get("keepAwakeMode")
        .and_then(Value::as_str)
        .filter(|m| matches!(*m, "always" | "agent" | "off"))
        .unwrap_or("off");
    let available = cfg!(target_os = "macos");
    let active = available && mode == "always";
    json!({
        "available": available,
        "mode": mode,
        "active": active,
        "error": Value::Null,
    })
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
                "config": build_config_payload(&state),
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
                    "projectName": "Saint",
                    "groupsWorkspaceRoot": state.config.groups_workspace_root.to_string_lossy(),
                    "studioWorkspaceRoot": state.config.studio_workspace_root.to_string_lossy(),
                }
            });
            let ready = json!({
                "type": "ready",
                "payload": {
                    "at": Utc::now().to_rfc3339(),
                }
            });
            let handle = tokio::spawn(async move {
                if out_tx.send(encode_chunk(&request_id, welcome)).await.is_err() {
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
            let initial = json!({ "providers": cached_provider_statuses(&state, false) });
            spawn_snapshot_broadcast_stream(initial, rx, request_id, out_tx)
        }
        "server.subscribeKeepAwake" => {
            let rx = state.events.keep_awake.subscribe();
            let initial = json!({ "keepAwake": build_keep_awake_state(&load_settings(&state)) });
            spawn_snapshot_broadcast_stream(initial, rx, request_id, out_tx)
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
        "server.getConfig" => RpcOutcome::Unary(Ok(build_config_payload(&state))),
        "server.getSettings" => {
            RpcOutcome::Unary(Ok(redact_settings_for_client(load_settings(&state))))
        }
        "server.updateSettings" => {
            let mut current = load_settings(&state);
            let providers_changed = payload.get("providers").is_some()
                || payload.get("providerInstances").is_some();
            let keep_awake_changed = payload.get("keepAwakeMode").is_some();
            deep_merge(&mut current, payload);
            // Keep `serverPasswordConfigured` synchronized if opencode password was patched.
            if let Some(oc) = current
                .pointer_mut("/providers/opencode")
                .and_then(Value::as_object_mut)
            {
                if let Some(pw) = oc.get("serverPassword").and_then(Value::as_str) {
                    oc.insert("serverPasswordConfigured".into(), json!(!pw.trim().is_empty()));
                }
            }
            match save_settings(&state, &current) {
                Ok(()) => {
                    let view = redact_settings_for_client(current.clone());
                    let _ = state.events.settings.send(json!({ "settings": view }));
                    let _ = state.events.config.send(json!({
                        "type": "settingsUpdated",
                        "payload": { "settings": view },
                    }));
                    if providers_changed {
                        let providers = cached_provider_statuses(&state, true);
                        broadcast_provider_statuses(&state, &providers);
                    }
                    if keep_awake_changed {
                        let _ = state
                            .events
                            .keep_awake
                            .send(json!({ "keepAwake": build_keep_awake_state(&current) }));
                    }
                    RpcOutcome::Unary(Ok(view))
                }
                Err(e) => RpcOutcome::Unary(Err(e)),
            }
        }
        "server.getRuntimeStatus" => RpcOutcome::Unary(Ok(json!({
            "available": true,
            "runtime": "rust",
            "uptimeMs": state.started_at.elapsed().as_millis() as u64,
            "sampleWindowMs": 1000,
            "sampleCount": 1,
            "delayP50Ms": 0.1,
            "delayP99Ms": 0.5,
            "delayMaxMs": 1.0,
            "utilization": 0.01,
            "stallWindowCount": 0,
            "maxStallMs": 0.0,
            "lastStall": Value::Null,
        }))),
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
                "label": "Local Rust Server",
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
            RpcOutcome::Unary(Ok(json!({
                "generatedAt": Utc::now().to_rfc3339(),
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
                "childProcesses": [],
                "childProcessTotalCount": 0,
                "childProcessTotalRssBytes": 0,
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
            let provider = payload.get("provider").and_then(Value::as_str).unwrap_or("");
            let mut settings = load_settings(&state);
            if let Some(enabled) = payload.get("enabled").and_then(Value::as_bool) {
                if let Some(obj) = settings.get_mut("providers").and_then(Value::as_object_mut) {
                    let entry = obj.entry(provider).or_insert_with(|| json!({}));
                    if let Some(eobj) = entry.as_object_mut() {
                        eobj.insert("enabled".into(), json!(enabled));
                    }
                }
            }
            let _ = save_settings(&state, &settings);
            let providers = cached_provider_statuses(&state, true);
            broadcast_provider_statuses(&state, &providers);
            RpcOutcome::Unary(Ok(json!({ "providers": providers })))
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
            let result = tokio::task::spawn_blocking(move || runtime.upsert(&rule, replacing.as_ref()))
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
                Some(Err(error)) => return invalid_keybinding_input(&format!("\"edits\": {error}")),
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
                    .collect();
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
        "server.listMcpConnectors" => {
            let now = Utc::now().to_rfc3339();
            let connectors: Vec<Value> = discover_mcp_servers(&state.config.home_dir, &state.config.cwd)
                .into_iter()
                .filter_map(|c| {
                    let name = c["name"].as_str()?.trim();
                    let url = c["url"].as_str()?.trim();
                    if name.is_empty() || url.is_empty() {
                        return None;
                    }
                    let server_name: String = name
                        .chars()
                        .map(|ch| if ch.is_ascii_alphanumeric() || ch == '_' { ch } else { '_' })
                        .collect();
                    Some(json!({
                        "connectorId": format!("mcp-{server_name}"),
                        "presetId": Value::Null,
                        "name": name,
                        "url": url,
                        "serverName": if server_name.is_empty() { "mcp_connector".to_string() } else { server_name },
                        "authKind": "none",
                        "status": "connected",
                        "createdAt": now,
                        "updatedAt": now,
                    }))
                })
                .collect();
            RpcOutcome::Unary(Ok(Value::Array(connectors)))
        }
        "server.getMcpConnectorSetup" => {
            let base = state.config.public_url.clone().unwrap_or_else(|| {
                let host = if crate::config::is_wildcard_host(&state.config.host) {
                    "127.0.0.1"
                } else {
                    state.config.host.as_str()
                };
                format!("http://{host}:{}", state.config.port)
            });
            RpcOutcome::Unary(Ok(json!({
                "redirectUrl": format!("{}/api/mcp-connectors/oauth/callback", base.trim_end_matches('/')),
            })))
        }
        "server.connectMcpConnector" | "server.disconnectMcpConnector" => {
            // Remote MCP OAuth connectors require the OAuth broker + encrypted token store.
            RpcOutcome::Unary(Err(RpcError::with_code(
                format!("Method not implemented: {method}"),
                "METHOD_NOT_FOUND",
            )))
        }
        "server.listWorktrees" => {
            let mut worktrees = Vec::new();
            if let Ok(rd) = std::fs::read_dir(&state.config.worktrees_dir) {
                for entry in rd.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        let workspace_root = resolve_worktree_workspace_root(&path)
                            .unwrap_or_else(|| path.to_string_lossy().into_owned());
                        worktrees.push(json!({
                            "path": path.to_string_lossy(),
                            "workspaceRoot": workspace_root,
                        }));
                    }
                }
            }
            RpcOutcome::Unary(Ok(json!({ "worktrees": worktrees })))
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
                if let Some(mut entry) = guard.remove(&key) {
                    let pid = entry.child.id().unwrap_or(pid_target.unwrap_or(1));
                    let _ = entry.child.kill().await;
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
                    .ok_or_else(|| {
                        RpcError::with_code("threadId is required", "INVALID_INPUT")
                    })?;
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
                let payload_mode = payload
                    .get("payloadMode")
                    .and_then(Value::as_str)
                    .unwrap_or("summary");
                let db = state
                    .db
                    .as_ref()
                    .ok_or_else(|| RpcError::new("Database unavailable"))?;
                let guard = db.lock().unwrap();
                match source {
                    "runtime" => guard
                        .read_thread_runtime_diagnostics(
                            thread_id,
                            before_seq,
                            limit,
                            event_types.as_deref(),
                            turn_id,
                        )
                        .map_err(|e| RpcError::new(e.to_string())),
                    "events" => guard
                        .read_thread_orchestration_diagnostics(
                            thread_id,
                            before_seq,
                            limit,
                            event_types.as_deref(),
                            payload_mode,
                        )
                        .map_err(|e| RpcError::new(e.to_string())),
                    other => Err(RpcError::with_code(
                        format!("Invalid diagnostics source: {other}"),
                        "INVALID_INPUT",
                    )),
                }
            })();
            RpcOutcome::Unary(res)
        }
        "server.prewarmVoice" => {
            let has_whisper = saint_providers::generic_cli::find_binary_on_path("whisper")
                || saint_providers::generic_cli::find_binary_on_path("ffmpeg");
            RpcOutcome::Unary(Ok(json!({ "ready": has_whisper })))
        }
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
                    crate::provider_usage::consume_codex_reset_credit(
                        &state, aid, ikey, credit_id,
                    )
                    .await,
                ),
                _ => RpcOutcome::Unary(Err(RpcError::with_code(
                    "accountId and idempotencyKey are required",
                    "INVALID_INPUT",
                ))),
            }
        }
        "server.transcribeVoice" => RpcOutcome::Unary(Err(RpcError::new(
            "Voice transcription is not configured on this server.",
        ))),
        "server.generateAutomationIntent" => {
            let message = payload
                .get("message")
                .or_else(|| payload.get("input"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let title = message
                .lines()
                .next()
                .unwrap_or("Automation")
                .trim()
                .chars()
                .take(160)
                .collect::<String>();
            let default_mode = payload
                .get("defaultMode")
                .and_then(Value::as_str)
                .filter(|m| matches!(*m, "standalone" | "heartbeat" | "dedicated"))
                .unwrap_or("standalone");
            let has_msg = !message.is_empty();
            RpcOutcome::Unary(Ok(json!({
                "isAutomation": has_msg,
                "confidence": if has_msg { 0.5 } else { 0.0 },
                "language": Value::Null,
                "name": if title.is_empty() { Value::Null } else { Value::String(title) },
                "taskPrompt": if has_msg { Value::String(message.to_string()) } else { Value::Null },
                "schedule": if has_msg { json!({ "type": "manual" }) } else { Value::Null },
                "mode": default_mode,
                "maxIterations": Value::Null,
                "completionPolicy": { "type": "none" },
                "missingFields": if has_msg { json!(["schedule"]) } else { json!(["schedule", "taskPrompt", "name"]) },
                "needsConfirmation": true,
                "reason": Value::Null,
            })))
        }
        "server.generateThreadRecap" => {
            let new_material = payload
                .get("newMaterial")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let prev = payload
                .get("previousRecap")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let recap = if !new_material.is_empty() {
                new_material.chars().take(600).collect::<String>()
            } else if !prev.is_empty() {
                prev.to_string()
            } else {
                "No recent activity.".to_string()
            };
            RpcOutcome::Unary(Ok(json!({ "recap": recap })))
        }

        // --- Provider RPCs ---
        "provider.listModels" => {
            let requested = payload.get("provider").and_then(Value::as_str).unwrap_or("");
            let requested_instance = payload
                .get("instanceId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let force = payload
                .get("refresh")
                .map(|v| v.as_str() == Some("now") || v.as_bool() == Some(true))
                .unwrap_or(false);
            let state_c = state.clone();
            let statuses = tokio::task::spawn_blocking(move || cached_provider_statuses(&state_c, force))
                .await
                .unwrap_or_else(|_| Value::Array(Vec::new()));
            let found = statuses.as_array().and_then(|arr| {
                if let Some(inst) = requested_instance {
                    if let Some(m) = arr.iter().find(|s| s["instanceId"].as_str() == Some(inst)) {
                        return Some(m);
                    }
                }
                arr.iter().find(|s| s["provider"].as_str() == Some(requested))
            });
            match found {
                Some(st) => RpcOutcome::Unary(Ok(json!({
                    "models": st["models"],
                    "source": if force { "live" } else { "cache" },
                    "cached": !force,
                }))),
                None => {
                    if let Ok(kind) = serde_json::from_value::<saint_contracts::ProviderKind>(json!(requested)) {
                        let models = serde_json::to_value(default_models_for_provider(kind))
                            .unwrap_or_else(|_| json!([]));
                        RpcOutcome::Unary(Ok(json!({
                            "models": models,
                            "source": "static",
                            "cached": true,
                        })))
                    } else {
                        RpcOutcome::Unary(Err(RpcError::new(format!("Unknown provider: {requested}"))))
                    }
                }
            }
        }
        "provider.listSkills" | "provider.listSkillsCatalog" => {
            let cwd = payload
                .get("cwd")
                .and_then(Value::as_str)
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| state.config.cwd.clone());
            let settings = load_settings(&state);
            let disabled: std::collections::HashSet<String> = settings
                .pointer("/skills/disabled")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(|s| s.to_ascii_lowercase())
                        .collect()
                })
                .unwrap_or_default();
            let skills = discover_skills(&state.config.home_dir, &cwd, &disabled);
            RpcOutcome::Unary(Ok(json!({ "skills": skills })))
        }
        "provider.listCommands" => {
            let cwd = payload
                .get("cwd")
                .and_then(Value::as_str)
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| state.config.cwd.clone());
            let commands = discover_markdown_entries(&state.config.home_dir, &cwd, "commands");
            RpcOutcome::Unary(Ok(json!({ "commands": commands })))
        }
        "provider.listAgents" => {
            let cwd = payload
                .get("cwd")
                .and_then(Value::as_str)
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| state.config.cwd.clone());
            let agents: Vec<Value> = discover_markdown_entries(&state.config.home_dir, &cwd, "agents")
                .into_iter()
                .filter_map(|entry| {
                    let name = entry["name"].as_str()?.trim().to_string();
                    if name.is_empty() {
                        return None;
                    }
                    let mut agent = json!({ "name": name, "displayName": name });
                    let path = entry["path"].as_str().unwrap_or_default();
                    let raw = std::fs::read_to_string(path).unwrap_or_default();
                    if let Some(description) = entry["description"].as_str().map(str::trim).filter(|d| !d.is_empty()) {
                        agent["description"] = Value::String(description.to_string());
                    }
                    if let Some(model) = parse_frontmatter_field(&raw, "model").map(|m| m.trim().to_string()).filter(|m| !m.is_empty()) {
                        agent["model"] = Value::String(model);
                    }
                    Some(agent)
                })
                .collect();
            RpcOutcome::Unary(Ok(json!({ "agents": agents, "source": "filesystem" })))
        }
        "provider.listPlugins" => RpcOutcome::Unary(Ok(handle_list_plugins(&state, &payload))),
        "provider.readPlugin" => RpcOutcome::Unary(handle_read_plugin(&state, &payload)),
        "provider.getComposerCapabilities" => {
            let provider = payload
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("claudeAgent");
            RpcOutcome::Unary(Ok(json!({
                "provider": provider,
                "supportsSkillMentions": true,
                "supportsSkillDiscovery": true,
                "supportsNativeSlashCommandDiscovery": true,
                "supportsPluginMentions": true,
                "supportsPluginDiscovery": true,
                "supportsRuntimeModelList": false,
                "supportsThreadCompaction": true,
                "supportsThreadImport": false,
            })))
        }
        "provider.getContextUsage" => {
            let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or("");
            let cwd = payload
                .get("cwd")
                .and_then(Value::as_str)
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| state.config.cwd.clone());
            let msg_tokens: usize = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.get_thread_json(thread_id).ok().flatten())
                .and_then(|t| t["messages"].as_array().cloned())
                .map(|msgs| {
                    msgs.iter()
                        .map(|m| m["text"].as_str().unwrap_or("").len() / 4)
                        .sum()
                })
                .unwrap_or(0);
            let mut memory_files = Vec::new();
            for candidate in ["AGENTS.md", "CLAUDE.md"] {
                let p = cwd.join(candidate);
                if let Ok(meta) = std::fs::metadata(&p) {
                    memory_files.push(json!({
                        "path": p.to_string_lossy(),
                        "type": "Project",
                        "tokens": (meta.len() as usize) / 4,
                    }));
                }
            }
            let project_agents_dir = cwd.join(".claude").join("agents");
            let agents: Vec<Value> = discover_markdown_entries(&state.config.home_dir, &cwd, "agents")
                .into_iter()
                .map(|entry| {
                    let path = std::path::PathBuf::from(entry["path"].as_str().unwrap_or_default());
                    let source = if path.starts_with(&project_agents_dir) { "projectSettings" } else { "userSettings" };
                    let tokens = std::fs::metadata(&path).map_or(0, |meta| meta.len() / 4);
                    json!({ "agentType": entry["name"], "source": source, "tokens": tokens })
                })
                .collect();
            RpcOutcome::Unary(Ok(json!({
                "supported": true,
                "live": true,
                "categories": [
                    { "name": "Messages", "tokens": msg_tokens },
                ],
                "mcpTools": [],
                "deferredBuiltinTools": [],
                "systemTools": [],
                "systemPromptSections": [],
                "memoryFiles": memory_files,
                "agents": agents,
            })))
        }
        "provider.getMcpStatus" => {
            let cwd = payload
                .get("cwd")
                .and_then(Value::as_str)
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| state.config.cwd.clone());
            let servers = discover_mcp_servers(&state.config.home_dir, &cwd);
            RpcOutcome::Unary(Ok(json!({
                "supported": true,
                "live": true,
                "servers": servers,
            })))
        }
        "provider.compactThread" => {
            let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or("");
            if !thread_id.is_empty() {
                if let Ok(mut map) = state.claude_sessions.lock() {
                    map.remove(thread_id);
                }
            }
            RpcOutcome::Unary(Ok(Value::Null))
        }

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
            RpcOutcome::Unary(Ok(build_profile_token_stats(&state, utc_offset_minutes).await))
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
            RpcOutcome::Unary(Ok(build_recap(&state, &from, &to, &boundaries)))
        }
        "studio.listThreadOutputs" => {
            let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or("");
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
                                .to_rfc3339();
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
        "economy.status" => RpcOutcome::Unary(Ok(build_economy_status(&state).await)),
        "economy.update" => {
            let mut settings_val = load_settings(&state);
            let mut eco = settings_val.get("economy").cloned().unwrap_or_else(default_economy_settings);
            deep_merge(&mut eco, payload);
            if let Some(obj) = settings_val.as_object_mut() {
                obj.insert("economy".to_string(), eco);
            }
            let _ = save_settings(&state, &settings_val);
            RpcOutcome::Unary(Ok(build_economy_status(&state).await))
        }
        "economy.agent" => {
            let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or("");
            let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
            if !thread_id.is_empty() && action == "hibernate" {
                if let Ok(mut map) = state.claude_sessions.lock() {
                    map.remove(thread_id);
                }
            }
            RpcOutcome::Unary(Ok(build_economy_status(&state).await))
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
                let now = Utc::now().to_rfc3339();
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
            let now = Utc::now().to_rfc3339();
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
            guard.presence.insert(client_id, entry);
            let presences: Vec<Value> = guard.presence.values().cloned().collect();
            drop(guard);
            let _ = state.events.ui_sync.send(json!({
                "type": "presenceUpdated",
                "presences": presences,
            }));
            RpcOutcome::Unary(Ok(Value::Null))
        }
        "device.list" => RpcOutcome::Unary(Ok(json!({
            "devices": [],
            "availability": device_availability(),
        }))),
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
                    "attachPhase": Value::Null,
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
        "computer.getStatus" => RpcOutcome::Unary(Ok(computer_status_snapshot(&state))),
        "computer.getThreadState" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match thread_id {
                Some(tid) => {
                    let status = computer_status_snapshot(&state);
                    RpcOutcome::Unary(Ok(json!({
                        "threadId": tid,
                        "version": 0,
                        "computerId": status["computerId"],
                        "windows": [],
                        "screenSize": { "width": 1, "height": 1 },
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
        "computer.getAuditHistory" => RpcOutcome::Unary(Ok(json!({
            "entries": [],
            "nextCursor": Value::Null,
            "truncated": false,
            "status": "missing",
        }))),
        // Desktop-only runtime: `apps/desktop-rust/src/cua_host.rs` owns `cua-driver` and
        // `SAINT_CUA_HOST_SOCKET` for live screen capture, window enumeration, accessibility
        // inspection, and input injection. Standalone `saint-server` has no desktop compositor host.
        "computer.getScreenSize" | "computer.getState" | "computer.listWindows" => {
            RpcOutcome::Unary(Err(RpcError::with_code(
                format!("Desktop computer-use runtime is owned by apps/desktop-rust (cua_host): {method}"),
                "METHOD_NOT_FOUND",
            )))
        }
        // macOS-only runtime: iOS Simulator UI inspection requires the Xcode CoreSimulator
        // Swift helper (`apps/server/native/device-helper`), not available in standalone Rust server.
        "device.describeUi" => RpcOutcome::Unary(Err(RpcError::with_code(
            "iOS Simulator UI inspection requires the macOS Xcode device-helper runtime.",
            "METHOD_NOT_FOUND",
        ))),
        "device.status" | "computer.status" => RpcOutcome::Unary(Ok(json!({
            "platform": std::env::consts::OS,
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
        ("vscode-insiders", &["code-insiders"], &["Visual Studio Code - Insiders"]),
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
        ("webstorm", &["webstorm", "wstorm", "webstorm64", "webstorm.sh"], &["WebStorm"]),
        (
            "pycharm",
            &["pycharm", "charm", "pycharm64", "pycharm.sh", "pycharm-professional"],
            &["PyCharm", "PyCharm Professional", "PyCharm CE"],
        ),
        ("phpstorm", &["phpstorm", "pstorm", "phpstorm64", "phpstorm.sh"], &["PhpStorm"]),
        ("goland", &["goland", "goland64", "goland.sh"], &["GoLand"]),
        ("clion", &["clion", "clion64", "clion.sh"], &["CLion"]),
        ("rider", &["rider", "rider64", "rider.sh"], &["Rider"]),
        ("rubymine", &["rubymine", "mine", "rubymine64", "rubymine.sh"], &["RubyMine"]),
        ("datagrip", &["datagrip", "datagrip64", "datagrip.sh"], &["DataGrip"]),
        ("rustrover", &["rustrover", "rustrover64", "rustrover.sh"], &["RustRover"]),
        ("android-studio", &["studio", "android-studio", "studio.sh"], &["Android Studio"]),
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
                    Path::new("/Applications").join(format!("{app}.app")).exists()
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
                if let Some(obj) = state.pointer_mut("/projects").and_then(Value::as_object_mut) {
                    obj.insert("expandedProjectCwds".into(), v.clone());
                }
            }
        }
        "projects.setOrder" => {
            if let Some(v) = op.get("projectOrderCwds").filter(|v| v.is_array()) {
                if let Some(obj) = state.pointer_mut("/projects").and_then(Value::as_object_mut) {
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
                if let Some(obj) = state.pointer_mut("/projects").and_then(Value::as_object_mut) {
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
                state.pointer_mut("/appearance").and_then(Value::as_object_mut),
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

fn discover_skills(
    home_dir: &std::path::Path,
    cwd: &std::path::Path,
    disabled: &std::collections::HashSet<String>,
) -> Vec<Value> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let roots = [
        ("project", cwd.join(".claude").join("skills")),
        ("project", cwd.join(".codex").join("skills")),
        ("claude", home_dir.join(".claude").join("skills")),
        ("codex", home_dir.join(".codex").join("skills")),
        ("saint", home_dir.join(".gemini").join("config").join("skills")),
    ];
    for (scope, root) in roots {
        let Ok(rd) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in rd.flatten() {
            let skill_md = entry.path().join("SKILL.md");
            let Ok(raw) = std::fs::read_to_string(&skill_md) else {
                continue;
            };
            let fallback = entry.file_name().to_string_lossy().to_string();
            let name = parse_frontmatter_field(&raw, "name")
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(fallback);
            if name.trim().is_empty() || !seen.insert(name.clone()) {
                continue;
            }
            let enabled = !disabled.contains(&name.to_ascii_lowercase());
            let mut item = json!({
                "name": name,
                "path": skill_md.to_string_lossy(),
                "enabled": enabled,
                "scope": scope,
            });
            if let Some(description) = parse_frontmatter_field(&raw, "description")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
            {
                item["description"] = Value::String(description);
            }
            out.push(item);
        }
    }
    out
}

fn discover_markdown_entries(
    home_dir: &std::path::Path,
    cwd: &std::path::Path,
    subdir: &str,
) -> Vec<Value> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let roots = [
        cwd.join(".claude").join(subdir),
        home_dir.join(".claude").join(subdir),
    ];
    for root in roots {
        let Ok(rd) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if !seen.insert(stem.to_string()) {
                continue;
            }
            let raw = std::fs::read_to_string(&path).unwrap_or_default();
            let description = parse_frontmatter_field(&raw, "description")
                .or_else(|| raw.lines().find(|l| !l.trim().is_empty()).map(ToString::to_string))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let mut item = json!({
                "name": stem,
                "path": path.to_string_lossy(),
            });
            if let Some(desc) = description {
                item["description"] = Value::String(desc);
            }
            out.push(item);
        }
    }
    out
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
            "platform": std::env::consts::OS,
        })
    }
}

fn computer_status_snapshot(state: &AppState) -> Value {
    let has_cua_socket = std::env::var("SAINT_CUA_HOST_SOCKET")
        .ok()
        .is_some_and(|s| !s.trim().is_empty() && Path::new(s.trim()).exists());
    let availability = if has_cua_socket {
        json!({ "kind": "available", "backend": "cua-host" })
    } else {
        json!({
            "kind": "backend-unavailable",
            "message": "Computer control host helper is not connected.",
        })
    };
    json!({
        "provisionable": false,
        "computerId": state.config.server_instance_id,
        "availability": availability,
        "health": {
            "status": if has_cua_socket { "connected" } else { "unavailable" },
            "consecutiveFailures": 0,
            "reconnects": 0,
            "captureAvailable": has_cua_socket,
        },
        "capabilities": {
            "windows": has_cua_socket,
            "windowBounds": has_cua_socket,
            "stacking": false,
            "capture": has_cua_socket,
            "input": has_cua_socket,
            "clipboard": has_cua_socket,
            "focus": has_cua_socket,
            "raise": has_cua_socket,
            "ghostCursor": false,
            "visibleDesktop": has_cua_socket,
        },
        "inputStopped": false,
    })
}

fn default_economy_settings() -> Value {
    json!({
        "idleMinutes": 15,
        "warnUsedPct": 80,
        "criticalUsedPct": 92,
        "seatCap": Value::Null,
        "hubShared": [],
    })
}

async fn build_economy_status(state: &Arc<AppState>) -> Value {
    let settings_val = load_settings(state);
    let eco = settings_val
        .get("economy")
        .cloned()
        .unwrap_or_else(default_economy_settings);
    let warn_pct = eco["warnUsedPct"].as_f64().unwrap_or(80.0);
    let crit_pct = eco["criticalUsedPct"].as_f64().unwrap_or(92.0);
    let seat_cap = eco["seatCap"].as_u64();

    let (total_mb, used_mb, stall_pct) = read_host_memory_metrics();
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

    let running_turn_ids: HashSet<String> = state
        .active_turn_cancels
        .lock()
        .await
        .keys()
        .cloned()
        .collect();
    let resumable_ids: HashSet<String> = state
        .claude_sessions
        .lock()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();

    let mut agents: Vec<Value> = Vec::new();
    let mut active_seats: usize = running_turn_ids.len();
    if let Some(db_mutex) = &state.db {
        if let Ok(db) = db_mutex.lock() {
            if let Ok(raw) = db.query_stats_raw_data() {
                let mut seen = HashSet::new();
                for s in raw.sessions {
                    seen.insert(s.thread_id.clone());
                    let is_active = running_turn_ids.contains(&s.thread_id) || s.status == "running";
                    if is_active && !running_turn_ids.contains(&s.thread_id) {
                        active_seats += 1;
                    }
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
                        "resumable": resumable_ids.contains(&s.thread_id) || true,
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

    let used_pct = if total_mb > 0 {
        (used_mb as f64 / total_mb as f64) * 100.0
    } else {
        0.0
    };
    let level = if used_pct >= crit_pct {
        "critical"
    } else if used_pct >= warn_pct {
        "warn"
    } else {
        "ok"
    };
    let admission = if level == "critical" {
        Some(format!("Host memory usage is critical ({used_pct:.0}%)."))
    } else if let Some(cap) = seat_cap {
        if active_seats as u64 >= cap {
            Some(format!("All {cap} active agent seats are in use."))
        } else {
            None
        }
    } else {
        None
    };

    let sample = json!({
        "at": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "totalMb": total_mb,
        "usedMb": used_mb,
        "stallPct": stall_pct,
        "agentRssMb": total_agent_rss_mb,
        "level": level,
    });

    json!({
        "settings": eco,
        "latest": sample,
        "samples": [sample],
        "seatsUsed": active_seats,
        "admission": admission,
        "agents": agents,
        "processes": processes,
        "hub": [],
    })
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
                raw.lines()
                    .find(|l| l.starts_with("some "))
                    .and_then(|l| {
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
            .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<u64>().ok())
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
                used_mb = (active_pages + wired_pages + compressed_pages)
                    .saturating_mul(page_size)
                    / (1024 * 1024);
            }
        }
        return (total_mb, used_mb.min(total_mb), None);
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        (0, 0, None)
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
            .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<u64>().ok())
            .map(|kb| kb / 1024)
            .unwrap_or(0)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        0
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
        "codex" | "claudeAgent" | "antigravity" | "cursor" | "grok" | "droid" | "opencode" | "devin"
    )
}

fn heatmap_intensity(count: u64, max_count: u64) -> u64 {
    if count == 0 || max_count == 0 {
        return 0;
    }
    let ratio = count as f64 / max_count as f64;
    if ratio >= 0.75 {
        4
    } else if ratio >= 0.5 {
        3
    } else if ratio >= 0.25 {
        2
    } else {
        1
    }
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
    let initials: String = home_basename
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(2)
        .collect::<String>()
        .to_uppercase();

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
                        let entry = proj_prompts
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

    // Build 180-day heatmap ending today.
    let max_day_count = day_counts.values().copied().max().unwrap_or(0);
    let mut heatmap = Vec::with_capacity(180);
    for days_ago in (0..180i64).rev() {
        let d = today_date - chrono::Duration::days(days_ago);
        let cnt = day_counts.get(&d).copied().unwrap_or(0);
        let weekday = d.weekday().num_days_from_sunday() as i64;
        heatmap.push(json!({
            "day": d.format("%Y-%m-%d").to_string(),
            "count": cnt,
            "weekday": weekday,
            "intensity": heatmap_intensity(cnt, max_day_count),
        }));
    }

    // Peak 4-hour active window.
    let total_prompts = raw.prompts.len() as u64;
    let (active_start, active_end, active_turns, active_label) = if total_prompts > 0 {
        let mut best_start = 0usize;
        let mut best_sum = 0u64;
        for h in 0..24 {
            let sum: u64 = (0..4).map(|d| hour_counts[(h + d) % 24]).sum();
            if sum > best_sum {
                best_sum = sum;
                best_start = h;
            }
        }
        let end_h = (best_start + 4) % 24;
        (
            Value::from(best_start as i64),
            Value::from(end_h as i64),
            best_sum,
            Value::String(format!("{best_start:02}:00–{end_h:02}:00")),
        )
    } else {
        (Value::Null, Value::Null, 0, Value::Null)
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
            "defaultHandle": format!("@{home_basename}"),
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

fn parse_formatted_tokens(raw: &str) -> Option<u64> {
    let token = raw.split_whitespace().next()?.trim();
    if token.is_empty() {
        return None;
    }
    let upper = token.to_ascii_uppercase();
    let (num_str, mult) = if let Some(s) = upper.strip_suffix('B') {
        (s, 1_000_000_000.0)
    } else if let Some(s) = upper.strip_suffix('M') {
        (s, 1_000_000.0)
    } else if let Some(s) = upper.strip_suffix('K') {
        (s, 1_000.0)
    } else {
        (upper.as_str(), 1.0)
    };
    let val: f64 = num_str.replace(',', "").parse().ok()?;
    if !val.is_finite() || val < 0.0 {
        return None;
    }
    Some((val * mult).round() as u64)
}

async fn build_profile_token_stats(state: &Arc<AppState>, utc_offset_minutes: i64) -> Value {
    let snapshots = crate::provider_usage::list_provider_usage(state.clone(), false, None).await;
    let mut total_tokens: u64 = 0;
    let mut providers_with_tokens: Vec<String> = Vec::new();
    let mut provider_totals: HashMap<String, u64> = HashMap::new();

    for snap in &snapshots {
        let Some(prov) = snap["provider"].as_str() else {
            continue;
        };
        if !is_valid_provider_kind(prov) {
            continue;
        }
        let Some(lines) = snap["usageLines"].as_array() else {
            continue;
        };
        // Prefer the 30d window total as best local archive estimate.
        let best = lines
            .iter()
            .filter_map(|l| {
                l.get("totalTokens")
                    .and_then(Value::as_u64)
                    .or_else(|| l.get("value").and_then(Value::as_str).and_then(parse_formatted_tokens))
            })
            .max()
            .unwrap_or(0);
        if best > 0 {
            total_tokens = total_tokens.saturating_add(best);
            *provider_totals.entry(prov.to_string()).or_insert(0) += best;
            if !providers_with_tokens.iter().any(|p| p == prov) {
                providers_with_tokens.push(prov.to_string());
            }
        }
    }

    if total_tokens == 0 {
        return json!({
            "available": false,
            "lifetimeTotalTokens": Value::Null,
            "peakDayTokens": Value::Null,
            "peakDay": Value::Null,
            "providers": [],
            "unavailableProviders": [],
            "topProvider": Value::Null,
            "topProviderPercent": Value::Null,
            "models": [],
            "heatmapMetric": "tokens",
            "heatmap": [],
        });
    }

    let now = Utc::now();
    let today_date = (now + chrono::Duration::minutes(utc_offset_minutes)).date_naive();
    let today_str = today_date.format("%Y-%m-%d").to_string();
    let (top_prov, top_pct) = provider_totals
        .iter()
        .max_by_key(|(_, v)| *v)
        .map(|(p, v)| {
            let pct = ((*v as f64 / total_tokens as f64) * 1000.0).round() / 10.0;
            (Value::String(p.clone()), Value::from(pct))
        })
        .unwrap_or((Value::Null, Value::Null));

    let models: Vec<Value> = provider_totals
        .into_iter()
        .map(|(p, tok)| {
            let pct = ((tok as f64 / total_tokens as f64) * 1000.0).round() / 10.0;
            json!({
                "provider": p,
                "instanceId": p,
                "model": p,
                "tokens": tok,
                "percent": pct,
            })
        })
        .collect();

    json!({
        "available": true,
        "lifetimeTotalTokens": total_tokens,
        "peakDayTokens": total_tokens,
        "peakDay": today_str,
        "providers": providers_with_tokens,
        "unavailableProviders": [],
        "topProvider": top_prov,
        "topProviderPercent": top_pct,
        "models": models,
        "heatmapMetric": "tokens",
        "heatmap": [{
            "day": today_date.format("%Y-%m-%d").to_string(),
            "count": total_tokens,
            "weekday": today_date.weekday().num_days_from_sunday() as i64,
            "intensity": 4,
        }],
    })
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

fn build_recap(state: &Arc<AppState>, from: &str, to: &str, boundaries: &[String]) -> Value {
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
            if in_range(&t.requested_at) {
                turns += 1;
                if t.state == "error" {
                    failed_turns += 1;
                }
                if let (Ok(s), Some(Ok(e))) = (
                    DateTime::parse_from_rfc3339(&t.requested_at),
                    t.completed_at.as_deref().map(DateTime::parse_from_rfc3339),
                ) {
                    let ms = (e.with_timezone(&Utc) - s.with_timezone(&Utc))
                        .num_milliseconds()
                        .max(0) as u64;
                    agent_work_ms = agent_work_ms.saturating_add(ms);
                }
            }
        }
        json!({
            "from": slot_from,
            "to": slot_to,
            "prompts": prompts,
            "chats": chats.len(),
            "turns": turns.max(prompts),
            "failedTurns": failed_turns,
            "agentWorkMs": agent_work_ms,
            "tokens": { "user": 0, "automation": 0, "agent": 0 },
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
                "tokens": 0,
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
            let prov = if is_valid_provider_kind(&p) {
                p
            } else {
                "unknown".to_string()
            };
            json!({
                "provider": prov,
                "model": m,
                "turns": c,
                "tokens": 0,
            })
        })
        .collect();

    json!({
        "generatedAt": now_str,
        "totals": compute_slot(from, to),
        "slots": slots,
        "projects": projects,
        "models": models,
        "unavailableProviders": [],
    })
}

fn resolve_worktree_workspace_root(worktree_path: &Path) -> Option<String> {
    let dot_git = worktree_path.join(".git");
    let raw = std::fs::read_to_string(&dot_git).ok()?;
    let gitdir_str = raw.trim().strip_prefix("gitdir:")?.trim();
    let gitdir = Path::new(gitdir_str);
    // `.git/worktrees/<name>` -> parent of `.git` is main workspace root.
    let commondir = gitdir.parent()?.parent()?;
    if commondir.file_name().and_then(|n| n.to_str()) == Some(".git") {
        return commondir.parent().map(|p| p.to_string_lossy().into_owned());
    }
    None
}

// ---------------------------------------------------------------------------
// External MCP integration helpers
// ---------------------------------------------------------------------------

fn server_base_url(state: &AppState) -> String {
    state
        .config
        .public_url
        .clone()
        .unwrap_or_else(|| {
            let host = if crate::config::is_wildcard_host(&state.config.host) {
                "127.0.0.1"
            } else {
                state.config.host.as_str()
            };
            format!("http://{host}:{}", state.config.port)
        })
        .trim_end_matches('/')
        .to_string()
}

fn build_external_mcp_stdio(state: &AppState, integration_id: &str) -> Value {
    let base_url = server_base_url(state);
    json!({
        "command": "saint",
        "args": [
            "mcp",
            "stdio",
            "--integration",
            integration_id,
            "--server-url",
            base_url,
        ],
    })
}

fn build_external_mcp_setup_command(client_kind: &str, pairing_code: &str, base_url: &str) -> String {
    match client_kind {
        "claudeCode" => format!(
            "claude mcp add saint -- saint mcp pair --code {pairing_code} --server-url {base_url}"
        ),
        "codex" => format!(
            "codex mcp add saint -- saint mcp pair --code {pairing_code} --server-url {base_url}"
        ),
        _ => format!("saint mcp pair --code {pairing_code} --server-url {base_url}"),
    }
}

fn format_external_mcp_integration(state: &AppState, rec: &ExternalMcpIntegrationRecord) -> Value {
    let allowed: Vec<Value> = rec
        .allowed_projects
        .iter()
        .map(|p| json!({ "projectId": p.project_id, "title": p.title }))
        .collect();
    json!({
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
        "stdio": build_external_mcp_stdio(state, &rec.integration_id),
    })
}

fn sha256_str(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

fn handle_create_external_mcp_integration(state: &AppState, payload: &Value) -> Result<Value, RpcError> {
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 120)
        .ok_or_else(|| RpcError::with_code("Integration name is required (1..120 chars).", "INVALID_INPUT"))?;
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

    let integration_id = format!("mcp-{}", Uuid::new_v4());
    let now = Utc::now();
    let expires_at = (now + chrono::Duration::days(expires_in_days))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let pairing_code = format!("smp_{}", crate::auth::generate_pairing_credential());
    let pairing_hash = sha256_str(&pairing_code);
    let pairing_expires_at = (now + chrono::Duration::minutes(15))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);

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
            4,
        )
        .map_err(|e| RpcError::new(e.to_string()))?;

    let integration = format_external_mcp_integration(state, &record);
    let stdio = build_external_mcp_stdio(state, &record.integration_id);
    let setup_command =
        build_external_mcp_setup_command(&record.client_kind, &pairing_code, &server_base_url(state));

    Ok(json!({
        "integration": integration,
        "pairingCode": pairing_code,
        "pairingExpiresAt": pairing_expires_at,
        "setupCommand": setup_command,
        "stdio": stdio,
    }))
}

fn handle_refresh_external_mcp_pairing(state: &AppState, payload: &Value) -> Result<Value, RpcError> {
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
    if existing.revoked_at.is_some() || existing.paired_at.is_some() || existing.expires_at <= now_str
    {
        return Err(RpcError::with_code(
            "Only an active, not-yet-paired integration can receive a new pairing code.",
            "CONFLICT",
        ));
    }
    let pairing_code = format!("smp_{}", crate::auth::generate_pairing_credential());
    let pairing_hash = sha256_str(&pairing_code);
    let pairing_expires_at = (now + chrono::Duration::minutes(15))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let record = guard
        .refresh_external_mcp_pairing_code(integration_id, &pairing_hash, &pairing_expires_at)
        .map_err(|e| RpcError::new(e.to_string()))?
        .ok_or_else(|| {
            RpcError::with_code(
                "Only an active, not-yet-paired integration can receive a new pairing code.",
                "CONFLICT",
            )
        })?;
    let integration = format_external_mcp_integration(state, &record);
    let stdio = build_external_mcp_stdio(state, &record.integration_id);
    let setup_command =
        build_external_mcp_setup_command(&record.client_kind, &pairing_code, &server_base_url(state));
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
    let resolved_mp = std::fs::canonicalize(marketplace_path)
        .unwrap_or_else(|_| marketplace_path.to_path_buf());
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
        let local_dir = if provider == "droid" { ".factory" } else { ".claude" };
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
            let manifest = read_json_object(&mp_path.join(plugin_meta_dir).join("marketplace.json"))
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
                    let installed = installed_ids.contains_key(&id) || enabled_map.contains_key(&id);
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
                        .and_then(|m| m.get("author").and_then(|a| a.get("name")).and_then(Value::as_str))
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
        orphan_by_mp.entry(mp_name.to_string()).or_default().push(json!({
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

fn handle_list_plugins(state: &AppState, payload: &Value) -> Value {
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("claudeAgent");
    let settings = load_settings(state);
    let enabled = settings
        .pointer(&format!("/providers/{provider}/enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if !enabled {
        return json!({
            "marketplaces": [],
            "marketplaceLoadErrors": [],
            "remoteSyncError": Value::Null,
            "featuredPluginIds": [],
            "source": "disabled",
            "cached": false,
        });
    }
    let home_override = payload.get("homePath").and_then(Value::as_str);
    let cwd = payload.get("cwd").and_then(Value::as_str).map(PathBuf::from);
    let (marketplaces, load_errors, source) =
        discover_provider_marketplaces(provider, &state.config.home_dir, home_override, cwd.as_deref());
    json!({
        "marketplaces": marketplaces,
        "marketplaceLoadErrors": load_errors,
        "remoteSyncError": Value::Null,
        "featuredPluginIds": [],
        "source": source,
        "cached": false,
    })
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
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("claudeAgent");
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
    let home_override = payload.get("homePath").and_then(Value::as_str);
    let cwd = payload.get("cwd").and_then(Value::as_str).map(PathBuf::from);
    let (marketplaces, _, source) =
        discover_provider_marketplaces(provider, &state.config.home_dir, home_override, cwd.as_deref());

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

#[cfg(test)]
mod tests {
    use super::*;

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

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn external_mcp_create_list_refresh_and_revoke_flow() {
        let state = AppState::with_db(None, None);
        let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            db.upsert_project(
                "proj-mcp",
                "project",
                "Demo",
                "/tmp",
                None,
                "[]",
                false,
                None,
                &now,
                &now,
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
        assert!(created["pairingCode"].as_str().unwrap().starts_with("smp_"));
        assert!(created["setupCommand"].as_str().unwrap().contains("codex mcp add"));

        let refreshed = handle_refresh_external_mcp_pairing(&state, &json!({ "integrationId": id }))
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
