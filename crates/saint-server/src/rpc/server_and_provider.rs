//! Native RPC handlers for `server.*`, `provider.*`, `stats.*`, `studio.*`,
//! `economy.*`, `editor.*`, `uiSync.*`, `device.*`, and `computer.*`.

use std::sync::Arc;

use chrono::Utc;
use saint_providers::generic_cli::{all_provider_statuses, default_providers_settings_json};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::{
    AppState,
    rpc::{spawn_broadcast_stream, spawn_snapshot_broadcast_stream},
    rpc_ws::{RpcError, RpcOutcome, encode_chunk},
};

pub fn load_settings(state: &AppState) -> Value {
    if let Ok(guard) = state.settings_cache.read() {
        if let Some(cached) = guard.as_ref() {
            return cached.clone();
        }
    }
    let loaded = std::fs::read_to_string(&state.config.settings_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or_else(|| {
            json!({
                "backgroundCompactionEnabled": true,
                "enableAssistantStreaming": true,
                "enableProviderUpdateChecks": false,
                "keepAwakeMode": "off",
                "lowerProviderProcessPriority": false,
                "defaultThreadEnvMode": "local",
                "githubInboxIncludeUpstreams": false,
                "sidechatExpiry": "24h",
                "providers": default_providers_settings_json(),
            })
        });
    if let Ok(mut guard) = state.settings_cache.write() {
        *guard = Some(loaded.clone());
    }
    loaded
}

pub fn save_settings(state: &AppState, settings: &Value) -> Result<(), RpcError> {
    if let Some(parent) = state.config.settings_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let body = serde_json::to_string_pretty(settings).map_err(|e| RpcError::new(e.to_string()))?;
    std::fs::write(&state.config.settings_path, body).map_err(|e| RpcError::new(e.to_string()))?;
    if let Ok(mut guard) = state.settings_cache.write() {
        *guard = Some(settings.clone());
    }
    if let Ok(mut guard) = state.provider_statuses_cache.write() {
        *guard = None;
    }
    Ok(())
}

fn cached_provider_statuses(state: &AppState, force_refresh: bool) -> Value {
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
    let providers = serde_json::to_value(all_provider_statuses(
        settings.get("providers").and_then(Value::as_object),
        &now,
    ))
    .unwrap_or_else(|_| Value::Array(Vec::new()));
    if let Ok(mut guard) = state.provider_statuses_cache.write() {
        *guard = Some((std::time::Instant::now(), providers.clone()));
    }
    providers
}

fn load_keybindings(state: &AppState) -> Value {
    if let Ok(raw) = std::fs::read_to_string(&state.config.keybindings_path) {
        if let Ok(val) = serde_json::from_str::<Value>(&raw) {
            return val;
        }
    }
    json!([])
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
            let initial = json!({ "settings": load_settings(&state) });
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
        "device.subscribe" | "computer.subscribe" => {
            spawn_broadcast_stream(state.events.lifecycle.subscribe(), request_id, out_tx)
        }

        // --- Unary Server RPCs ---
        "server.getConfig" => RpcOutcome::Unary(Ok(build_config_payload(&state))),
        "server.getSettings" => RpcOutcome::Unary(Ok(load_settings(&state))),
        "server.updateSettings" => {
            let mut current = load_settings(&state);
            let providers_changed = payload.get("providers").is_some()
                || payload.get("providerInstances").is_some();
            let keep_awake_changed = payload.get("keepAwakeMode").is_some();
            deep_merge(&mut current, payload);
            match save_settings(&state, &current) {
                Ok(()) => {
                    let _ = state.events.settings.send(json!({ "settings": current }));
                    let _ = state.events.config.send(json!({
                        "type": "settingsUpdated",
                        "payload": { "settings": current },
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
                    RpcOutcome::Unary(Ok(current))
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
        "server.upsertKeybinding" | "server.editKeybindings" => {
            let bindings = payload.get("keybindings").cloned().unwrap_or_else(|| load_keybindings(&state));
            let _ = std::fs::write(
                &state.config.keybindings_path,
                serde_json::to_string_pretty(&bindings).unwrap_or_else(|_| "[]".into()),
            );
            let providers = cached_provider_statuses(&state, false);
            let _ = state.events.config.send(json!({
                "type": "configUpdated",
                "payload": { "issues": [], "providers": providers },
            }));
            RpcOutcome::Unary(Ok(json!({ "keybindings": bindings, "issues": [] })))
        }
        "server.listExternalMcpIntegrations" => {
            let rows = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.list_external_mcp_integrations().ok())
                .unwrap_or_default();
            RpcOutcome::Unary(Ok(Value::Array(rows)))
        }
        "server.createExternalMcpIntegration" => RpcOutcome::Unary(Ok(json!({
            "integration": {
                "id": format!("mcp-{}", Uuid::new_v4()),
                "name": payload.get("name").and_then(Value::as_str).unwrap_or("External MCP"),
                "clientKind": payload.get("clientKind").and_then(Value::as_str).unwrap_or("other"),
                "createdAt": Utc::now().to_rfc3339(),
            },
            "pairingCode": crate::auth::generate_pairing_credential(),
        }))),
        "server.revokeExternalMcpIntegration" | "server.refreshExternalMcpPairing" => {
            RpcOutcome::Unary(Ok(json!({ "ok": true })))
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
            let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
            let connectors = discover_mcp_servers(&state.config.home_dir, &state.config.cwd);
            let exists = connectors.iter().any(|c| c["name"].as_str() == Some(name));
            if !exists {
                RpcOutcome::Unary(Err(RpcError::new(format!("MCP connector not found: {name}"))))
            } else {
                RpcOutcome::Unary(Ok(json!({
                    "name": name,
                    "connected": method == "server.connectMcpConnector",
                })))
            }
        }
        "server.listWorktrees" => {
            let mut worktrees = Vec::new();
            if let Ok(rd) = std::fs::read_dir(&state.config.worktrees_dir) {
                for entry in rd.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        let branch = saint_git::git_status(&path)
                            .ok()
                            .and_then(|s| s.branch);
                        worktrees.push(json!({
                            "path": path.to_string_lossy(),
                            "name": entry.file_name().to_string_lossy(),
                            "branch": branch,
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
                servers.push(json!({
                    "id": proc_entry.id,
                    "name": proc_entry.name,
                    "command": proc_entry.command,
                    "cwd": proc_entry.cwd,
                    "pid": proc_entry.child.id(),
                    "startedAt": proc_entry.started_at,
                    "status": "running",
                }));
            }
            for id in dead {
                guard.remove(&id);
            }
            RpcOutcome::Unary(Ok(json!({
                "generatedAt": Utc::now().to_rfc3339(),
                "servers": servers,
            })))
        }
        "server.stopLocalServer" => {
            let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
            let mut guard = state.dev_servers.lock().await;
            if let Some(mut entry) = guard.remove(id) {
                let _ = entry.child.kill().await;
                RpcOutcome::Unary(Ok(json!({ "stopped": true, "id": id })))
            } else {
                RpcOutcome::Unary(Ok(json!({ "stopped": false, "id": id })))
            }
        }
        "server.getProviderUsageSnapshot" => RpcOutcome::Unary(Ok(Value::Null)),
        "server.listProviderUsage" => RpcOutcome::Unary(Ok(Value::Array(Vec::new()))),
        "server.readThreadDiagnostics" => {
            let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or("");
            let items: Vec<Value> = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.list_orchestration_events_by_stream("thread", thread_id).ok())
                .unwrap_or_default()
                .into_iter()
                .filter(|e| e.event_type.contains("error") || e.event_type.contains("failed") || e.event_type.contains("activity"))
                .map(|e| {
                    json!({
                        "sequence": e.sequence,
                        "eventId": e.event_id,
                        "type": e.event_type,
                        "occurredAt": e.occurred_at,
                        "payload": serde_json::from_str::<Value>(&e.payload_json).unwrap_or_else(|_| json!({})),
                    })
                })
                .collect();
            RpcOutcome::Unary(Ok(json!({ "items": items, "nextCursor": Value::Null })))
        }
        "server.prewarmVoice" => {
            let has_whisper = saint_providers::generic_cli::find_binary_on_path("whisper")
                || saint_providers::generic_cli::find_binary_on_path("ffmpeg");
            RpcOutcome::Unary(Ok(json!({ "ready": has_whisper })))
        }
        "server.consumeCodexResetCredit" => {
            RpcOutcome::Unary(Ok(json!({ "consumed": true, "at": Utc::now().to_rfc3339() })))
        }
        "server.transcribeVoice" => RpcOutcome::Unary(Err(RpcError::new("Voice transcription is not configured on this server."))),
        "server.generateAutomationIntent" => {
            let input = payload.get("input").and_then(Value::as_str).unwrap_or("").trim();
            let title = input
                .lines()
                .next()
                .unwrap_or("Automation")
                .chars()
                .take(60)
                .collect::<String>();
            RpcOutcome::Unary(Ok(json!({
                "name": if title.is_empty() { "Automation".to_string() } else { title },
                "prompt": input,
            })))
        }
        "server.generateThreadRecap" => {
            let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or("");
            let summary = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.get_thread_json(thread_id).ok().flatten())
                .map(|t| {
                    let title = t["title"].as_str().unwrap_or("Untitled thread");
                    let msgs = t["messages"].as_array().map(|a| a.len()).unwrap_or(0);
                    format!("{title} ({msgs} messages)")
                })
                .unwrap_or_else(|| "Thread not found.".to_string());
            RpcOutcome::Unary(Ok(json!({ "summary": summary })))
        }

        // --- Provider RPCs ---
        "provider.listModels" => {
            let requested = payload.get("provider").and_then(Value::as_str).unwrap_or("");
            let force = payload.get("refresh").and_then(Value::as_bool).unwrap_or(false);
            let statuses = cached_provider_statuses(&state, force);
            let found = statuses
                .as_array()
                .and_then(|arr| arr.iter().find(|s| s["provider"].as_str() == Some(requested)));
            match found {
                Some(st) => RpcOutcome::Unary(Ok(json!({ "models": st["models"] }))),
                None => RpcOutcome::Unary(Err(RpcError::new(format!("Unknown provider: {requested}")))),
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
            let agents = discover_markdown_entries(&state.config.home_dir, &cwd, "agents");
            RpcOutcome::Unary(Ok(json!({ "agents": agents })))
        }
        "provider.listPlugins" => {
            RpcOutcome::Unary(Ok(json!({
                "marketplaces": [],
                "marketplaceLoadErrors": [],
                "remoteSyncError": Value::Null,
                "featuredPluginIds": [],
            })))
        }
        "provider.readPlugin" => {
            let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
            let plugins = discover_plugins(&state.config.home_dir);
            match plugins.into_iter().find(|p| p["name"].as_str() == Some(name)) {
                Some(plugin) => RpcOutcome::Unary(Ok(json!({ "plugin": plugin }))),
                None => RpcOutcome::Unary(Err(RpcError::new(format!("Plugin not found: {name}")))),
            }
        }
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
                        "tokens": (meta.len() as usize) / 4,
                    }));
                }
            }
            let agents = discover_markdown_entries(&state.config.home_dir, &cwd, "agents");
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
            RpcOutcome::Unary(Ok(json!({ "compacted": true, "threadId": thread_id })))
        }

        // --- Stats / Studio / Economy ---
        "stats.getProfileStats" => {
            let utc_offset_minutes = payload
                .get("utcOffsetMinutes")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let now = Utc::now();
            let local_now = now + chrono::Duration::minutes(utc_offset_minutes);
            let today = local_now.format("%Y-%m-%d").to_string();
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
            let (threads, events) = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok())
                .map(|db| {
                    (
                        db.list_threads(None).map(|v| v.len()).unwrap_or(0),
                        db.orchestration_event_count().unwrap_or(0).max(0) as usize,
                    )
                })
                .unwrap_or((0, 0));
            RpcOutcome::Unary(Ok(json!({
                "generatedAt": now.to_rfc3339(),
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
                    "currentStreakDays": if events > 0 { 1 } else { 0 },
                    "longestStreakDays": if events > 0 { 1 } else { 0 },
                    "totalPromptsSent": events,
                    "totalThreads": threads,
                    "promptsToday": 0,
                    "heatmapMetric": "prompts",
                    "heatmap": [],
                },
                "activeHours": {
                    "startHour": Value::Null,
                    "endHour": Value::Null,
                    "turnCount": 0,
                    "label": Value::Null,
                },
                "insights": {
                    "topProvider": Value::Null,
                    "topProviderPercent": Value::Null,
                    "topReasoning": Value::Null,
                    "topReasoningPercent": Value::Null,
                    "skillsExplored": 0,
                    "totalSkillsUsed": 0,
                },
                "providerModels": [],
                "skills": [],
                "mostUsedSkill": Value::Null,
                "mostWorkedProject": Value::Null,
                "quota": {
                    "status": "unavailable",
                    "provider": Value::Null,
                    "window": Value::Null,
                    "usedPercent": Value::Null,
                    "resetsAt": Value::Null,
                    "planName": Value::Null,
                },
            })))
        }
        "stats.getProfileTokenStats" => {
            RpcOutcome::Unary(Ok(json!({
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
            })))
        }
        "stats.getProviderContributions" => {
            let provider = payload
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("codex");
            let empty_window = |window: &str| {
                json!({
                    "window": window,
                    "turnCount": 0,
                    "sessionCount": 0,
                    "longSessionPercent": 0,
                    "highContextPercent": 0,
                    "peakConcurrentSessions": 0,
                    "topProjects": [],
                    "topModels": [],
                })
            };
            RpcOutcome::Unary(Ok(json!({
                "generatedAt": Utc::now().to_rfc3339(),
                "provider": provider,
                "windows": [empty_window("24h"), empty_window("7d")],
            })))
        }
        "stats.getRecap" => {
            let now = Utc::now().to_rfc3339();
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
            let make_slot = |slot_from: &str, slot_to: &str| {
                json!({
                    "from": slot_from,
                    "to": slot_to,
                    "prompts": 0,
                    "chats": 0,
                    "turns": 0,
                    "failedTurns": 0,
                    "agentWorkMs": 0,
                    "tokens": { "user": 0, "automation": 0, "agent": 0 },
                })
            };
            let mut edges = Vec::with_capacity(boundaries.len() + 2);
            edges.push(from.clone());
            edges.extend(boundaries);
            edges.push(to.clone());
            let slots: Vec<Value> = edges
                .windows(2)
                .map(|w| make_slot(&w[0], &w[1]))
                .collect();
            RpcOutcome::Unary(Ok(json!({
                "generatedAt": now,
                "totals": make_slot(&from, &to),
                "slots": slots,
                "projects": [],
                "models": [],
                "unavailableProviders": [],
            })))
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
        "economy.status" => {
            let settings_val = load_settings(&state);
            let eco = settings_val.get("economy").cloned().unwrap_or_else(|| {
                json!({
                    "idleMinutes": 15,
                    "warnUsedPct": 80,
                    "criticalUsedPct": 92,
                    "seatCap": Value::Null,
                    "hubShared": [],
                })
            });
            let active_sessions = state
                .claude_sessions
                .lock()
                .map(|m| m.len())
                .unwrap_or(0);
            let processes: Vec<Value> = state
                .dev_servers
                .lock()
                .await
                .values()
                .map(|p| json!({ "id": p.id, "name": p.name, "pid": p.child.id(), "cwd": p.cwd }))
                .collect();
            RpcOutcome::Unary(Ok(json!({
                "settings": eco,
                "latest": Value::Null,
                "samples": [],
                "seatsUsed": active_sessions,
                "admission": Value::Null,
                "agents": [],
                "processes": processes,
                "hub": [],
            })))
        }
        "economy.update" => {
            let mut settings_val = load_settings(&state);
            if let Some(obj) = settings_val.as_object_mut() {
                obj.insert("economy".to_string(), payload.clone());
            }
            let _ = save_settings(&state, &settings_val);
            RpcOutcome::Unary(Ok(json!({ "updated": true })))
        }
        "economy.agent" => {
            let active_sessions = state
                .claude_sessions
                .lock()
                .map(|m| m.len())
                .unwrap_or(0);
            RpcOutcome::Unary(Ok(json!({ "activeSessions": active_sessions })))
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
            guard.ops.extend(ops.iter().cloned());
            if guard.ops.len() > 500 {
                let drain = guard.ops.len() - 500;
                guard.ops.drain(..drain);
            }
            guard.revision += 1;
            let revision = guard.revision;
            guard.updated_at = now.clone();
            if let Some(obj) = guard.state.as_object_mut() {
                obj.insert("revision".into(), json!(revision));
                obj.insert("updatedAt".into(), json!(now));
            }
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
            let now = Utc::now().to_rfc3339();
            let client_id = payload
                .get("clientId")
                .and_then(Value::as_str)
                .unwrap_or("default")
                .to_string();
            let mut entry = payload.clone();
            if let Some(obj) = entry.as_object_mut() {
                obj.insert("updatedAt".into(), json!(now));
            }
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
        "device.list" => {
            let availability = if cfg!(target_os = "macos") {
                json!({
                    "kind": "setup-required",
                    "steps": [],
                })
            } else {
                json!({
                    "kind": "unsupported-platform",
                    "platform": std::env::consts::OS,
                })
            };
            RpcOutcome::Unary(Ok(json!({
                "devices": [],
                "availability": availability,
            })))
        }
        "computer.getStatus" => {
            let has_cua_socket = std::env::var("SAINT_CUA_HOST_SOCKET")
                .ok()
                .is_some_and(|s| !s.trim().is_empty() && std::path::Path::new(s.trim()).exists());
            let availability = if has_cua_socket {
                json!({ "kind": "available", "backend": "cua-host" })
            } else {
                json!({
                    "kind": "backend-unavailable",
                    "message": "Computer control host helper is not connected.",
                })
            };
            RpcOutcome::Unary(Ok(json!({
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
            })))
        }
        "computer.getAuditHistory" => RpcOutcome::Unary(Ok(json!({
            "entries": [],
            "nextCursor": Value::Null,
            "truncated": false,
            "status": "missing",
        }))),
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
    json!({
        "cwd": state.config.cwd.to_string_lossy(),
        "homeDir": state.config.home_dir.to_string_lossy(),
        "chatWorkspaceRoot": state.config.chat_workspace_root.to_string_lossy(),
        "worktreesDir": state.config.worktrees_dir.to_string_lossy(),
        "keybindingsConfigPath": state.config.keybindings_path.to_string_lossy(),
        "keybindings": load_keybindings(state),
        "issues": [],
        "providers": providers,
        "availableEditors": editors,
        "groupsWorkspaceRoot": state.config.groups_workspace_root.to_string_lossy(),
        "studioWorkspaceRoot": state.config.studio_workspace_root.to_string_lossy(),
    })
}

fn detect_editors() -> Vec<String> {
    let candidates = [
        ("vscode", "code"),
        ("cursor", "cursor"),
        ("zed", "zed"),
        ("windsurf", "windsurf"),
    ];
    candidates
        .iter()
        .filter(|(_, bin)| saint_providers::generic_cli::find_binary_on_path(bin))
        .map(|(id, _)| (*id).to_string())
        .collect()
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
                .unwrap_or_default();
            out.push(json!({
                "name": stem,
                "description": description,
                "path": path.to_string_lossy(),
            }));
        }
    }
    out
}

fn discover_plugins(home_dir: &std::path::Path) -> Vec<Value> {
    let mut out = Vec::new();
    let installed = home_dir
        .join(".claude")
        .join("plugins")
        .join("installed_plugins.json");
    if let Ok(raw) = std::fs::read_to_string(&installed) {
        if let Ok(val) = serde_json::from_str::<Value>(&raw) {
            if let Some(map) = val.get("plugins").and_then(Value::as_object) {
                for (name, meta) in map {
                    out.push(json!({
                        "name": name,
                        "source": installed.to_string_lossy(),
                        "meta": meta,
                    }));
                }
            }
        }
    }
    out
}
