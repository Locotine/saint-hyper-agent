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
    rpc::spawn_broadcast_stream,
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
            spawn_broadcast_stream(state.events.config.subscribe(), request_id, out_tx)
        }
        "server.subscribeSettings" => {
            spawn_broadcast_stream(state.events.settings.subscribe(), request_id, out_tx)
        }
        "server.subscribeLifecycle" => {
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
            let rx = state.events.lifecycle.subscribe();
            let handle = tokio::spawn(async move {
                let _ = out_tx.send(encode_chunk(&request_id, welcome)).await;
                let mut rx = rx;
                while let Ok(ev) = rx.recv().await {
                    if out_tx.send(encode_chunk(&request_id, ev)).await.is_err() {
                        break;
                    }
                }
            });
            RpcOutcome::Stream(handle)
        }
        "server.subscribeProviderStatuses" => {
            spawn_broadcast_stream(state.events.lifecycle.subscribe(), request_id, out_tx)
        }
        "server.subscribeKeepAwake" => {
            spawn_broadcast_stream(state.events.lifecycle.subscribe(), request_id, out_tx)
        }
        "uiSync.subscribe" => spawn_broadcast_stream(state.events.ui_sync.subscribe(), request_id, out_tx),
        "device.subscribe" | "computer.subscribe" => {
            spawn_broadcast_stream(state.events.lifecycle.subscribe(), request_id, out_tx)
        }

        // --- Unary Server RPCs ---
        "server.getConfig" => RpcOutcome::Unary(Ok(build_config_payload(&state))),
        "server.getSettings" => RpcOutcome::Unary(Ok(load_settings(&state))),
        "server.updateSettings" => {
            let mut current = load_settings(&state);
            deep_merge(&mut current, payload);
            match save_settings(&state, &current) {
                Ok(()) => {
                    let _ = state.events.settings.send(json!({ "type": "updated", "settings": current }));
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
        "server.getDiagnostics" => RpcOutcome::Unary(Ok(json!({
            "runtime": "rust",
            "version": state.config.server_build,
            "uptimeMs": state.started_at.elapsed().as_millis() as u64,
            "dbPath": state.config.db_path.to_string_lossy(),
            "staticDir": state.config.static_dir.to_string_lossy(),
            "authEnabled": state.config.requires_auth(),
            "issues": [],
        }))),
        "server.refreshProviders" => {
            let providers = cached_provider_statuses(&state, true);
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
            RpcOutcome::Unary(Ok(json!({ "providers": providers })))
        }
        "server.upsertKeybinding" | "server.editKeybindings" => {
            let bindings = payload.get("keybindings").cloned().unwrap_or_else(|| load_keybindings(&state));
            let _ = std::fs::write(
                &state.config.keybindings_path,
                serde_json::to_string_pretty(&bindings).unwrap_or_else(|_| "[]".into()),
            );
            RpcOutcome::Unary(Ok(json!({ "keybindings": bindings, "issues": [] })))
        }
        "server.listExternalMcpIntegrations" => {
            let list = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok()?.list_external_mcp_integrations().ok())
                .unwrap_or_default();
            RpcOutcome::Unary(Ok(json!({ "integrations": list })))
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
        "server.listMcpConnectors" => RpcOutcome::Unary(Ok(json!({ "connectors": [] }))),
        "server.getMcpConnectorSetup" => RpcOutcome::Unary(Ok(json!({ "configured": false }))),
        "server.connectMcpConnector" | "server.disconnectMcpConnector" => {
            RpcOutcome::Unary(Ok(json!({ "ok": true })))
        }
        "server.listWorktrees" => RpcOutcome::Unary(Ok(json!({ "worktrees": [] }))),
        "server.listLocalServers" => RpcOutcome::Unary(Ok(json!({
            "generatedAt": Utc::now().to_rfc3339(),
            "servers": [],
        }))),
        "server.stopLocalServer" => RpcOutcome::Unary(Ok(json!({ "stopped": false }))),
        "server.getProviderUsageSnapshot" => RpcOutcome::Unary(Ok(Value::Null)),
        "server.listProviderUsage" => RpcOutcome::Unary(Ok(Value::Array(Vec::new()))),
        "server.readThreadDiagnostics" => RpcOutcome::Unary(Ok(json!({ "items": [], "nextCursor": Value::Null }))),
        "server.prewarmVoice" | "server.consumeCodexResetCredit" => RpcOutcome::Unary(Ok(json!({ "ok": true }))),
        "server.transcribeVoice" => RpcOutcome::Unary(Err(RpcError::new("Voice transcription is not configured on this server."))),
        "server.generateAutomationIntent" => RpcOutcome::Unary(Ok(json!({ "name": "Automation", "prompt": payload.get("input").and_then(Value::as_str).unwrap_or("") }))),
        "server.generateThreadRecap" => RpcOutcome::Unary(Ok(json!({ "summary": "No recap generated." }))),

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
            RpcOutcome::Unary(Ok(json!({ "skills": [] })))
        }
        "provider.listCommands" => RpcOutcome::Unary(Ok(json!({ "commands": [] }))),
        "provider.listAgents" => RpcOutcome::Unary(Ok(json!({ "agents": [] }))),
        "provider.listPlugins" => RpcOutcome::Unary(Ok(json!({ "plugins": [] }))),
        "provider.readPlugin" => RpcOutcome::Unary(Err(RpcError::new("Plugin not found."))),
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
        "provider.getContextUsage" => RpcOutcome::Unary(Ok(json!({
            "supported": false,
            "live": false,
            "categories": [],
            "mcpTools": [],
            "deferredBuiltinTools": [],
            "systemTools": [],
            "systemPromptSections": [],
            "memoryFiles": [],
            "agents": [],
        }))),
        "provider.getMcpStatus" => RpcOutcome::Unary(Ok(json!({
            "supported": true,
            "live": false,
            "servers": [],
        }))),
        "provider.compactThread" => RpcOutcome::Unary(Ok(json!({ "ok": true }))),

        // --- Stats / Studio / Economy ---
        "stats.getProfileStats" => {
            let (projects, threads, events) = state
                .db
                .as_ref()
                .and_then(|db| db.lock().ok())
                .map(|db| {
                    (
                        db.list_projects().map(|v| v.len()).unwrap_or(0),
                        db.list_threads(None).map(|v| v.len()).unwrap_or(0),
                        db.orchestration_event_count().unwrap_or(0),
                    )
                })
                .unwrap_or((0, 0, 0));
            RpcOutcome::Unary(Ok(json!({
                "totalProjects": projects,
                "totalThreads": threads,
                "totalTurns": 0,
                "totalEvents": events,
                "totalMessages": 0,
                "totalInputTokens": 0,
                "totalOutputTokens": 0,
                "activeDays": 1,
                "currentStreakDays": 1,
                "longestStreakDays": 1,
                "updatedAt": Utc::now().to_rfc3339(),
            })))
        }
        "stats.getProfileTokenStats" => RpcOutcome::Unary(Ok(json!({
            "totalInputTokens": 0,
            "totalOutputTokens": 0,
            "byProvider": [],
            "daily": [],
        }))),
        "stats.getProviderContributions" => RpcOutcome::Unary(Ok(json!({ "contributions": [] }))),
        "stats.getRecap" => RpcOutcome::Unary(Ok(json!({ "summary": "", "highlights": [] }))),
        "studio.listThreadOutputs" => RpcOutcome::Unary(Ok(json!({ "outputs": [] }))),
        "economy.status" => RpcOutcome::Unary(Ok(json!({
            "settings": {
                "idleMinutes": 15,
                "warnUsedPct": 80,
                "criticalUsedPct": 92,
                "seatCap": Value::Null,
                "hubShared": [],
            },
            "latest": Value::Null,
            "samples": [],
            "seatsUsed": 0,
            "admission": Value::Null,
            "agents": [],
            "processes": [],
            "hub": [],
        }))),
        "economy.update" => RpcOutcome::Unary(Ok(json!({ "ok": true }))),
        "economy.agent" => RpcOutcome::Unary(Ok(json!({ "ok": true }))),

        // --- Editor / UI Sync / Device / Computer ---
        "editor.intelligence" => RpcOutcome::Unary(state.editor.request(payload).await),
        "editor.debug.start" => RpcOutcome::Unary(state.editor_debug.start(payload).await),
        "editor.debug.action" => RpcOutcome::Unary(state.editor_debug.action(payload).await),
        "editor.debug.poll" => RpcOutcome::Unary(state.editor_debug.poll(payload).await),
        "uiSync.seed" => RpcOutcome::Unary(Ok(json!({ "ops": [], "version": 0, "presence": [] }))),
        "uiSync.applyOps" => {
            let _ = state.events.ui_sync.send(payload.clone());
            RpcOutcome::Unary(Ok(json!({ "ok": true, "version": 1 })))
        }
        "uiSync.updatePresence" => RpcOutcome::Unary(Ok(json!({ "ok": true }))),
        m if m.starts_with("device.") || m.starts_with("computer.") => {
            RpcOutcome::Unary(Ok(json!({ "ok": true, "available": false })))
        }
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
