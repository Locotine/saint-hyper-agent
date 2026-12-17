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
    if let Ok(raw) = std::fs::read_to_string(&state.config.settings_path) {
        if let Ok(val) = serde_json::from_str::<Value>(&raw) {
            return val;
        }
    }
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
}

pub fn save_settings(state: &AppState, settings: &Value) -> Result<(), RpcError> {
    if let Some(parent) = state.config.settings_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let body = serde_json::to_string_pretty(settings).map_err(|e| RpcError::new(e.to_string()))?;
    std::fs::write(&state.config.settings_path, body).map_err(|e| RpcError::new(e.to_string()))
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
            let initial = build_config_payload(&state);
            let rx = state.events.config.subscribe();
            let handle = tokio::spawn(async move {
                let _ = out_tx
                    .send(encode_chunk(&request_id, json!({ "type": "snapshot", "config": initial })))
                    .await;
                let mut rx = rx;
                while let Ok(ev) = rx.recv().await {
                    if out_tx.send(encode_chunk(&request_id, ev)).await.is_err() {
                        break;
                    }
                }
            });
            RpcOutcome::Stream(handle)
        }
        "server.subscribeSettings" => {
            let initial = load_settings(&state);
            let rx = state.events.settings.subscribe();
            let handle = tokio::spawn(async move {
                let _ = out_tx
                    .send(encode_chunk(&request_id, json!({ "type": "snapshot", "settings": initial })))
                    .await;
                let mut rx = rx;
                while let Ok(ev) = rx.recv().await {
                    if out_tx.send(encode_chunk(&request_id, ev)).await.is_err() {
                        break;
                    }
                }
            });
            RpcOutcome::Stream(handle)
        }
        "server.subscribeLifecycle" => {
            let welcome = json!({
                "type": "welcome",
                "version": 1,
                "sequence": 1,
                "serverBuild": state.config.server_build,
                "serverInstanceId": state.config.server_instance_id,
                "cwd": state.config.cwd.to_string_lossy(),
                "timestamp": Utc::now().to_rfc3339(),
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
            let settings = load_settings(&state);
            let providers = all_provider_statuses(settings.get("providers").and_then(Value::as_object));
            let rx = state.events.lifecycle.subscribe();
            let handle = tokio::spawn(async move {
                let _ = out_tx
                    .send(encode_chunk(&request_id, json!({ "type": "snapshot", "providers": providers })))
                    .await;
                let mut rx = rx;
                while let Ok(_) = rx.recv().await {
                    // keep alive
                }
            });
            RpcOutcome::Stream(handle)
        }
        "server.subscribeKeepAwake" => {
            let rx = state.events.lifecycle.subscribe();
            let handle = tokio::spawn(async move {
                let _ = out_tx
                    .send(encode_chunk(&request_id, json!({ "mode": "off", "active": false })))
                    .await;
                let mut rx = rx;
                while let Ok(_) = rx.recv().await {}
            });
            RpcOutcome::Stream(handle)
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
        "server.getEnvironment" => RpcOutcome::Unary(Ok(json!({
            "environmentId": state.config.server_instance_id,
            "platform": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "runtime": "rust",
            "version": state.config.server_build,
            "baseDir": state.config.base_dir.to_string_lossy(),
            "cwd": state.config.cwd.to_string_lossy(),
        }))),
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
            let settings = load_settings(&state);
            let providers = all_provider_statuses(settings.get("providers").and_then(Value::as_object));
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
            let providers = all_provider_statuses(settings.get("providers").and_then(Value::as_object));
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
        "server.listLocalServers" => RpcOutcome::Unary(Ok(json!({ "servers": [] }))),
        "server.stopLocalServer" => RpcOutcome::Unary(Ok(json!({ "stopped": false }))),
        "server.getProviderUsageSnapshot" | "server.listProviderUsage" => {
            RpcOutcome::Unary(Ok(json!({ "snapshots": [], "updatedAt": Utc::now().to_rfc3339() })))
        }
        "server.readThreadDiagnostics" => RpcOutcome::Unary(Ok(json!({ "items": [], "nextCursor": Value::Null }))),
        "server.prewarmVoice" | "server.consumeCodexResetCredit" => RpcOutcome::Unary(Ok(json!({ "ok": true }))),
        "server.transcribeVoice" => RpcOutcome::Unary(Err(RpcError::new("Voice transcription is not configured on this server."))),
        "server.generateAutomationIntent" => RpcOutcome::Unary(Ok(json!({ "name": "Automation", "prompt": payload.get("input").and_then(Value::as_str).unwrap_or("") }))),
        "server.generateThreadRecap" => RpcOutcome::Unary(Ok(json!({ "summary": "No recap generated." }))),

        // --- Provider RPCs ---
        "provider.listModels" => {
            let requested = payload.get("provider").and_then(Value::as_str).unwrap_or("");
            let settings = load_settings(&state);
            let statuses = all_provider_statuses(settings.get("providers").and_then(Value::as_object));
            let found = statuses.into_iter().find(|s| {
                serde_json::to_value(s.provider)
                    .ok()
                    .and_then(|v| v.as_str().map(|k| k == requested))
                    .unwrap_or(false)
            });
            match found {
                Some(st) => RpcOutcome::Unary(Ok(json!({ "models": st.models }))),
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
        "provider.getComposerCapabilities" => RpcOutcome::Unary(Ok(json!({
            "supportsImages": true,
            "supportsFiles": true,
            "supportsEffort": true,
        }))),
        "provider.getContextUsage" => RpcOutcome::Unary(Ok(json!({
            "usedTokens": 0,
            "maxTokens": 200_000,
        }))),
        "provider.getMcpStatus" => RpcOutcome::Unary(Ok(json!({ "servers": [] }))),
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
            "enabled": true,
            "mode": "balanced",
            "maxConcurrentAgents": 4,
            "activeAgents": 0,
            "hibernatedAgents": 0,
            "cpuPercent": 0,
            "memoryPercent": 0,
            "updatedAt": Utc::now().to_rfc3339(),
        }))),
        "economy.update" => RpcOutcome::Unary(Ok(json!({ "ok": true }))),
        "economy.agent" => RpcOutcome::Unary(Ok(json!({ "ok": true }))),

        // --- Editor / UI Sync / Device / Computer ---
        "editor.intelligence" => RpcOutcome::Unary(Ok(json!({ "items": [] }))),
        "editor.debug.start" | "editor.debug.action" | "editor.debug.poll" => {
            RpcOutcome::Unary(Err(RpcError::new("Native debugger session is not active.")))
        }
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
    let settings = load_settings(state);
    let providers = all_provider_statuses(settings.get("providers").and_then(Value::as_object));
    json!({
        "cwd": state.config.cwd.to_string_lossy(),
        "keybindingsConfigPath": state.config.keybindings_path.to_string_lossy(),
        "keybindings": load_keybindings(state),
        "issues": [],
        "providers": providers,
        "availableEditors": detect_editors(),
        "settings": settings,
        "groupsWorkspaceRoot": state.config.groups_workspace_root.to_string_lossy(),
        "studioWorkspaceRoot": state.config.studio_workspace_root.to_string_lossy(),
        "runtime": "rust",
        "version": state.config.server_build,
        "auth": crate::auth::auth_descriptor(&state.config),
    })
}

fn detect_editors() -> Vec<Value> {
    let candidates = [
        ("vscode", "VS Code", "code"),
        ("cursor", "Cursor", "cursor"),
        ("zed", "Zed", "zed"),
        ("windsurf", "Windsurf", "windsurf"),
    ];
    candidates
        .iter()
        .filter(|(_, _, bin)| saint_providers::generic_cli::find_binary_on_path(bin))
        .map(|(id, name, bin)| json!({ "id": id, "name": name, "command": bin }))
        .collect()
}
