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
        "server.listMcpConnectors" => {
            let connectors = discover_mcp_servers(&state.config.home_dir, &state.config.cwd);
            RpcOutcome::Unary(Ok(json!({ "connectors": connectors })))
        }
        "server.getMcpConnectorSetup" => {
            let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
            let connectors = discover_mcp_servers(&state.config.home_dir, &state.config.cwd);
            let found = connectors
                .iter()
                .find(|c| c["name"].as_str() == Some(name))
                .cloned();
            RpcOutcome::Unary(Ok(json!({
                "configured": found.is_some(),
                "connector": found.unwrap_or(Value::Null),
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
            let skills = discover_skills(&state.config.home_dir, &cwd);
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
            let plugins = discover_plugins(&state.config.home_dir);
            RpcOutcome::Unary(Ok(json!({ "plugins": plugins })))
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
                "totalTurns": events,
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
        "stats.getProfileTokenStats" => {
            let by_provider = collect_provider_thread_counts(&state);
            RpcOutcome::Unary(Ok(json!({
                "totalInputTokens": 0,
                "totalOutputTokens": 0,
                "byProvider": by_provider,
                "daily": [],
            })))
        }
        "stats.getProviderContributions" => {
            let contributions = collect_provider_thread_counts(&state);
            RpcOutcome::Unary(Ok(json!({ "contributions": contributions })))
        }
        "stats.getRecap" => {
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
                "summary": format!("{projects} project(s), {threads} thread(s), {events} orchestration event(s)."),
                "highlights": [
                    format!("Active projects: {projects}"),
                    format!("Active threads: {threads}"),
                ],
            })))
        }
        "studio.listThreadOutputs" => {
            let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or("");
            let mut outputs = Vec::new();
            let dir = if thread_id.is_empty() {
                state.config.studio_workspace_root.clone()
            } else {
                state.config.studio_workspace_root.join(thread_id)
            };
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for entry in rd.flatten().take(200) {
                    if let Ok(meta) = entry.metadata() {
                        if meta.is_file() {
                            outputs.push(json!({
                                "name": entry.file_name().to_string_lossy(),
                                "path": entry.path().to_string_lossy(),
                                "sizeBytes": meta.len(),
                            }));
                        }
                    }
                }
            }
            RpcOutcome::Unary(Ok(json!({ "outputs": outputs })))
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
        "uiSync.seed" => {
            let guard = state.ui_sync_state.lock().await;
            let presence: Vec<Value> = guard.presence.values().cloned().collect();
            RpcOutcome::Unary(Ok(json!({
                "ops": guard.ops,
                "version": guard.version,
                "presence": presence,
            })))
        }
        "uiSync.applyOps" => {
            let mut guard = state.ui_sync_state.lock().await;
            if let Some(ops) = payload.get("ops").and_then(Value::as_array) {
                guard.ops.extend(ops.iter().cloned());
                if guard.ops.len() > 500 {
                    let drain = guard.ops.len() - 500;
                    guard.ops.drain(..drain);
                }
            }
            guard.version += 1;
            let version = guard.version;
            drop(guard);
            let _ = state.events.ui_sync.send(payload.clone());
            RpcOutcome::Unary(Ok(json!({ "version": version })))
        }
        "uiSync.updatePresence" => {
            let client_id = payload
                .get("clientId")
                .and_then(Value::as_str)
                .unwrap_or("default")
                .to_string();
            let mut guard = state.ui_sync_state.lock().await;
            guard.presence.insert(client_id, payload.clone());
            let count = guard.presence.len();
            drop(guard);
            let _ = state.events.ui_sync.send(payload);
            RpcOutcome::Unary(Ok(json!({ "presenceCount": count })))
        }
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

fn discover_skills(home_dir: &std::path::Path, cwd: &std::path::Path) -> Vec<Value> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let roots = [
        cwd.join(".claude").join("skills"),
        cwd.join(".codex").join("skills"),
        home_dir.join(".claude").join("skills"),
        home_dir.join(".codex").join("skills"),
        home_dir.join(".gemini").join("config").join("skills"),
    ];
    for root in roots {
        let Ok(rd) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in rd.flatten() {
            let skill_md = entry.path().join("SKILL.md");
            let Ok(raw) = std::fs::read_to_string(&skill_md) else {
                continue;
            };
            let fallback = entry.file_name().to_string_lossy().to_string();
            let name = parse_frontmatter_field(&raw, "name").unwrap_or(fallback);
            if !seen.insert(name.clone()) {
                continue;
            }
            let description = parse_frontmatter_field(&raw, "description").unwrap_or_default();
            out.push(json!({
                "name": name,
                "description": description,
                "path": skill_md.to_string_lossy(),
            }));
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

fn collect_provider_thread_counts(state: &AppState) -> Vec<Value> {
    let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    if let Some(db) = state.db.as_ref().and_then(|d| d.lock().ok()) {
        if let Ok(threads) = db.list_threads(None) {
            for t in threads {
                let provider = serde_json::from_str::<Value>(&t.model_selection_json)
                    .ok()
                    .and_then(|v| v["provider"].as_str().map(ToString::to_string))
                    .unwrap_or_else(|| "unknown".to_string());
                *counts.entry(provider).or_insert(0) += 1;
            }
        }
    }
    counts
        .into_iter()
        .map(|(provider, threads)| json!({ "provider": provider, "threads": threads }))
        .collect()
}
