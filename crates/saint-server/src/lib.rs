//! Saint Rust server — Strangler Fig front-door & native Rust runtime.
//!
//! Serves native Rust routes (`/api/rust/*`, streaming proxy, universal WS proxy
//! across `/`, `/ws`, `/ws/bootstrap`, `/ws/feature`, etc.) while keeping 100%
//! wire compatibility with existing Saint Web, Desktop, and CLI clients.

use std::path::PathBuf;
use std::sync::Arc;

pub mod agent_gateway;
mod async_questions;
pub mod attachment_cleanup;
pub mod auth;
mod background_compaction;
mod bounded_command;
mod browser_relay;
pub mod client_access;
mod computer;
pub mod config;
pub mod db_routes;
pub mod external_mcp_bridge;
mod external_mcp_http;
pub mod external_mcp_runtime;
pub mod gateway_stdio_proxy;
pub mod fast_tools_mcp;
mod git_checkpoints;
pub mod git_routes;
pub mod gitlab_auth;
pub mod harness_policy;
mod tool_rows;
pub(crate) mod token_usage;
mod hub_outputs;
mod file_response;
pub mod home_lock;
pub mod http_native;
pub mod keybindings;
pub mod idle_exit;
mod keep_awake;
mod file_library;
mod learning;
mod office_pdf;
pub mod orchestration_routes;
pub mod path_env;
pub mod pr_auto_fix;
pub mod process_diagnostics;
pub mod project_agent;
mod project_favicon;
pub(crate) mod project_agent_documents;
pub mod project_agent_library;
pub(crate) mod provider_health;
pub(crate) mod provider_instances;
mod provider_accounts;
mod claude_cache;
pub mod cyber_security;
mod local_servers;
mod editors;
mod github;
pub mod economy;
mod mcp_hub;
mod path_lock;
mod claude_model_catalog;
mod claude_monitor;
mod claude_notices;
mod claude_workflows;
mod codex_notices;
mod proposed_plans;
mod studio_workspace;
mod task_lists;
mod provider_requests;
mod runtime_journal;
pub mod provider_runtime;
pub mod provider_transcripts;
pub mod provider_usage;
pub mod rpc;
pub mod rpc_ws;
pub mod runtime_monitor;
pub mod terminal_images;
pub mod thread_diagnostics;
pub(crate) mod sap_bus;
pub(crate) mod todo_service;
pub mod voice_transcription;
pub mod workspace;
pub(crate) mod worktree_ownership;
pub mod ws_proxy;

pub(crate) mod managed_worktrees;
pub(crate) mod profile_stats;
pub(crate) mod self_hosted_models;
pub(crate) mod thread_lifecycle;
mod thread_git_metadata;
pub(crate) mod thread_purge;
pub(crate) mod thread_retention;

use axum::{
    body::Body,
    extract::{ws::WebSocketUpgrade, FromRequestParts, Request, State},
    http::{HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use reqwest::Client;
use saint_contracts::HealthResponse;
use saint_core::orchestration::OrchestrationSnapshot;
use saint_providers::ProviderRegistry;
use saint_sqlite::SqliteStore;
use saint_terminal::TerminalManager;
use tokio::sync::{broadcast, Mutex};

use crate::{auth::AuthRuntime, config::ServerConfig};

#[derive(Clone)]
pub struct EventBus {
    pub orchestration: broadcast::Sender<serde_json::Value>,
    pub orchestration_shell: broadcast::Sender<serde_json::Value>,
    pub todos: broadcast::Sender<serde_json::Value>,
    pub automations: broadcast::Sender<serde_json::Value>,
    pub project_agent: broadcast::Sender<serde_json::Value>,
    pub gitlab_auth: broadcast::Sender<serde_json::Value>,
    pub dev_servers: broadcast::Sender<serde_json::Value>,
    pub file_changes: broadcast::Sender<serde_json::Value>,
    pub workspace_changes: broadcast::Sender<serde_json::Value>,
    pub computer: broadcast::Sender<serde_json::Value>,
    pub device: broadcast::Sender<serde_json::Value>,
    pub config: broadcast::Sender<serde_json::Value>,
    pub provider_statuses: broadcast::Sender<serde_json::Value>,
    pub settings: broadcast::Sender<serde_json::Value>,
    pub lifecycle: broadcast::Sender<serde_json::Value>,
    pub ui_sync: broadcast::Sender<serde_json::Value>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self {
            orchestration: broadcast::channel(512).0,
            orchestration_shell: broadcast::channel(512).0,
            todos: broadcast::channel(128).0,
            automations: broadcast::channel(128).0,
            project_agent: broadcast::channel(128).0,
            gitlab_auth: broadcast::channel(32).0,
            dev_servers: broadcast::channel(64).0,
            file_changes: broadcast::channel(64).0,
            workspace_changes: broadcast::channel(64).0,
            computer: broadcast::channel(64).0,
            device: broadcast::channel(64).0,
            config: broadcast::channel(64).0,
            provider_statuses: broadcast::channel(64).0,
            settings: broadcast::channel(64).0,
            lifecycle: broadcast::channel(64).0,
            ui_sync: broadcast::channel(128).0,
        }
    }
}

const HOP_BY_HOP_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailers",
    "transfer-encoding",
    "upgrade",
];

fn is_hop_by_hop(name: &str) -> bool {
    HOP_BY_HOP_HEADERS
        .iter()
        .any(|h| h.eq_ignore_ascii_case(name))
}

pub struct DevServerProcess {
    pub id: String,
    pub name: String,
    pub command: String,
    pub cwd: String,
    pub started_at: String,
    pub child: tokio::process::Child,
}

#[derive(Clone)]
pub struct AppState {
    pub upstream_url: Option<String>,
    pub db_path: Option<PathBuf>,
    pub db: Option<Arc<std::sync::Mutex<SqliteStore>>>,
    pub config: Arc<ServerConfig>,
    pub auth: Arc<AuthRuntime>,
    pub terminal: TerminalManager,
    pub events: EventBus,
    pub(crate) keep_awake: keep_awake::Runtime,
    pub started_at: std::time::Instant,
    pub http_client: Client,
    pub orchestration: Arc<Mutex<OrchestrationSnapshot>>,
    pub providers: Arc<ProviderRegistry>,
    pub event_seq: Arc<std::sync::atomic::AtomicI64>,
    pub settings_cache: Arc<std::sync::RwLock<Option<serde_json::Value>>>,
    /// Held from reading the settings to saving them, so two changes never undo each other.
    pub settings_write: Arc<std::sync::Mutex<()>>,
    pub provider_statuses_cache:
        Arc<std::sync::RwLock<Option<(std::time::Instant, serde_json::Value)>>>,
    /// Held while provider CLIs are probed so concurrent cold callers share one probe.
    pub provider_statuses_refresh: Arc<std::sync::Mutex<()>>,
    pub(crate) provider_updates: Arc<provider_health::updates::Updates>,
    pub editors_cache: Arc<std::sync::OnceLock<Vec<String>>>,
    pub claude_sessions: Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>,
    pub editor: crate::rpc::editor::EditorIntelligenceRuntime,
    pub editor_debug: crate::rpc::editor_debug::EditorDebugRuntime,
    pub dev_servers: Arc<Mutex<std::collections::HashMap<String, DevServerProcess>>>,
    pub ui_sync_state: Arc<Mutex<UiSyncState>>,
    pub keybindings: Arc<keybindings::KeybindingsRuntime>,
    pub gitlab_auth: Arc<gitlab_auth::GitLabAuthRuntime>,
    pub provider_usage: Arc<provider_usage::ProviderUsageRuntime>,
    pub claude_model_catalog: Arc<claude_model_catalog::ClaudeModelCatalog>,
    pub(crate) digest_refreshes: Arc<project_agent::DigestRefreshes>,
    pub(crate) hub_quota: Arc<agent_gateway::HubQuota>,
    pub(crate) shell_outputs: Arc<rpc::orchestration::ShellOutputs>,
    pub(crate) digest_schedule: Arc<std::sync::Mutex<project_agent::DigestSchedule>>,
    pub library_locks: Arc<project_agent_library::LibraryLocks>,
    pub active_ws_connections: Arc<std::sync::atomic::AtomicUsize>,
    pub last_ws_activity_at: Arc<std::sync::Mutex<std::time::Instant>>,
    pub active_turn_cancels:
        Arc<Mutex<std::collections::HashMap<String, tokio::sync::oneshot::Sender<()>>>>,
    pub turn_runtime: Arc<provider_runtime::ThreadTurnRuntime>,
    #[cfg(test)]
    pub(crate) test_host_memory: Option<(u64, u64, Option<f64>)>,
    pub html_preview_grants:
        Arc<std::sync::Mutex<std::collections::HashMap<String, (PathBuf, String)>>>,
    pub local_file_preview_grants:
        Arc<std::sync::Mutex<std::collections::HashMap<String, (PathBuf, std::time::Instant)>>>,
    fast_tools_grants: fast_tools_mcp::Grants,
    /// Stdio MCP servers that every agent shares.
    pub(crate) mcp_hub: Arc<mcp_hub::McpHub>,
    pub(crate) economy: Arc<economy::Monitor>,
    /// Asks this server to shut down, as the desktop app does when it quits.
    pub quit: Arc<tokio::sync::Notify>,
    pub(crate) github: Arc<github::GitHub>,
    pub(crate) turn_checkouts: Arc<thread_git_metadata::TurnCheckouts>,
    pub(crate) held_turns: Arc<rpc::orchestration::cache_review::HeldTurns>,
    /// Claude processes waiting for their thread's next turn.
    pub(crate) claude_processes: Arc<rpc::orchestration::claude_live::ClaudeProcesses>,
    /// Upstream sessions and tool lists of MCP connectors, for Code Mode.
    connector_bridge: Arc<agent_gateway::code_mode::ConnectorBridge>,
    mcp_oauth: Arc<rpc::server_and_provider::mcp::oauth::Runtime>,
    /// The desktop whose MCP connectors apply, on a host that serves several; set only on the
    /// copies that `mcp::for_desktop` makes.
    connector_desktop: Option<Arc<str>>,
    computer: Arc<computer::Computer>,
    pub(crate) browser_relay: Arc<browser_relay::BrowserRelay>,
}

pub struct UiSyncState {
    pub state: serde_json::Value,
    pub revision: u64,
    pub updated_at: String,
    pub seeded: bool,
    pub ops: Vec<serde_json::Value>,
    pub presence: std::collections::HashMap<String, serde_json::Value>,
}

impl Default for UiSyncState {
    fn default() -> Self {
        Self {
            state: serde_json::json!({
                "version": 1,
                "seeded": false,
                "revision": 0,
                "updatedAt": "",
                "projects": {
                    "expandedProjectCwds": [],
                    "projectOrderCwds": [],
                    "projectNamesByCwd": {},
                    "projectAppearanceByCwd": {},
                    "remoteCollapsedKeys": [],
                },
                "threads": {
                    "nestedOpenThreadIds": [],
                    "pinnedProjectIds": [],
                    "pinnedThreadIds": [],
                    "pinnedProjectAgentIds": [],
                    "lastVisitedAtByThreadId": {},
                    "dismissedThreadStatusKeyByThreadId": {},
                    "projectThreadListExtraPagesByCwd": {},
                    "chatSectionExpanded": false,
                    "chatThreadListExtraPages": 0,
                },
                "sidebar": {
                    "showAutomationRunThreads": false,
                    "showChatsSection": true,
                    "showGroupsSection": true,
                    "sidebarProjectSortOrder": "manual",
                    "sidebarThreadSortOrder": "created_at",
                    "sidebarThreadAttentionFirst": false,
                    "activityViewEnabled": false,
                    "activityScope": null,
                    "activityGroupMode": "time",
                    "activeSpaceId": null,
                    "railItemOrder": [],
                    "hiddenRailItems": [],
                    "railShortcuts": [],
                },
                "appearance": {
                    "themeMode": null,
                    "themePackId": null,
                },
                "drafts": {
                    "draftPromptByThreadId": {},
                    "draftThreadsByThreadId": {},
                    "queuedTurnsByThreadId": {},
                },
            }),
            revision: 0,
            updated_at: String::new(),
            seeded: false,
            ops: Vec::new(),
            presence: std::collections::HashMap::new(),
        }
    }
}

impl AppState {
    pub fn new(upstream_url: Option<String>) -> Self {
        Self::with_db(upstream_url, None)
    }

    pub fn with_db(upstream_url: Option<String>, db_path: Option<PathBuf>) -> Self {
        let mut cfg = ServerConfig::from_env_and_args();
        // Unit tests must never read or write the developer's real ~/.saint (settings,
        // keybindings, secrets, worktrees): rebase every state path into a per-process temp dir.
        #[cfg(test)]
        {
            let base = std::env::temp_dir().join(format!("saint-unit-{}", std::process::id()));
            cfg.state_dir = base.join("userdata");
            cfg.db_path = cfg.state_dir.join("state.sqlite");
            cfg.settings_path = cfg.state_dir.join("settings.json");
            cfg.keybindings_path = cfg.state_dir.join("keybindings.json");
            cfg.attachments_dir = cfg.state_dir.join("attachments");
            cfg.logs_dir = cfg.state_dir.join("logs");
            cfg.worktrees_dir = base.join("worktrees");
            cfg.base_dir = base;
        }
        cfg.upstream_url = upstream_url.clone();
        if let Some(ref p) = db_path {
            cfg.db_path = p.clone();
        }
        Self::from_config_inner(cfg, db_path, upstream_url.is_none())
    }

    pub fn from_config(config: ServerConfig) -> Self {
        config.ensure_dirs();
        let db_path = Some(config.db_path.clone());
        let is_standalone = config.upstream_url.is_none();
        Self::from_config_inner(config, db_path, is_standalone)
    }

    fn from_config_inner(config: ServerConfig, db_path: Option<PathBuf>, open_rw_db: bool) -> Self {
        let db = if open_rw_db {
            if let Some(ref p) = db_path {
                SqliteStore::open_and_migrate(p)
                    .inspect_err(|error| tracing::error!(%error, "Database migration failed"))
                    .ok()
                    .map(|s| Arc::new(std::sync::Mutex::new(s)))
            } else {
                SqliteStore::open_in_memory()
                    .ok()
                    .and_then(|s| s.run_migrations().ok().map(|_| s))
                    .map(|s| Arc::new(std::sync::Mutex::new(s)))
            }
        } else {
            None
        };
        let initial_snapshot = db_path
            .as_deref()
            .map(orchestration_routes::replay_snapshot_from_sqlite)
            .unwrap_or_default();
        let initial_event_seq = db
            .as_ref()
            .and_then(|d| d.lock().ok()?.orchestration_max_sequence().ok())
            .unwrap_or(0);
        let initial_ui_sync = {
            let mut ui = UiSyncState::default();
            let path = config.state_dir.join("ui-sync-state.json");
            if let Ok(raw) = std::fs::read_to_string(&path) {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                    if val.is_object() {
                        ui.revision = val.get("revision").and_then(|v| v.as_u64()).unwrap_or(0);
                        ui.updated_at = val
                            .get("updatedAt")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        ui.seeded = val.get("seeded").and_then(|v| v.as_bool()).unwrap_or(true);
                        ui.state = val;
                    }
                }
            }
            ui
        };
        let keybindings = Arc::new(keybindings::KeybindingsRuntime::new(
            config.keybindings_path.clone(),
        ));
        let http_client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            upstream_url: config
                .upstream_url
                .as_ref()
                .map(|u| u.trim_end_matches('/').to_string()),
            db_path,
            db,
            terminal: TerminalManager::saved_in(config.logs_dir.join("terminals")),
            config: Arc::new(config),
            auth: Arc::new(AuthRuntime::default()),
            events: EventBus::default(),
            keep_awake: keep_awake::Runtime::default(),
            started_at: std::time::Instant::now(),
            http_client,
            orchestration: Arc::new(Mutex::new(initial_snapshot)),
            providers: Arc::new(ProviderRegistry::with_defaults()),
            event_seq: Arc::new(std::sync::atomic::AtomicI64::new(initial_event_seq)),
            settings_cache: Arc::new(std::sync::RwLock::new(None)),
            settings_write: Arc::new(std::sync::Mutex::new(())),
            provider_statuses_cache: Arc::new(std::sync::RwLock::new(None)),
            provider_statuses_refresh: Arc::new(std::sync::Mutex::new(())),
            provider_updates: Default::default(),
            editors_cache: Arc::new(std::sync::OnceLock::new()),
            claude_sessions: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            editor: crate::rpc::editor::EditorIntelligenceRuntime::new(),
            editor_debug: crate::rpc::editor_debug::EditorDebugRuntime::new(),
            dev_servers: Arc::new(Mutex::new(std::collections::HashMap::new())),
            ui_sync_state: Arc::new(Mutex::new(initial_ui_sync)),
            keybindings,
            gitlab_auth: Arc::new(gitlab_auth::GitLabAuthRuntime::default()),
            provider_usage: Arc::new(provider_usage::ProviderUsageRuntime::new()),
            claude_model_catalog: Default::default(),
            digest_refreshes: Default::default(),
            hub_quota: Default::default(),
            shell_outputs: Default::default(),
            digest_schedule: Default::default(),
            turn_checkouts: Default::default(),
            held_turns: Default::default(),
            library_locks: Arc::new(project_agent_library::LibraryLocks::default()),
            active_ws_connections: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            last_ws_activity_at: Arc::new(std::sync::Mutex::new(std::time::Instant::now())),
            active_turn_cancels: Arc::new(Mutex::new(std::collections::HashMap::new())),
            turn_runtime: Arc::new(provider_runtime::ThreadTurnRuntime::new()),
            #[cfg(test)]
            test_host_memory: None,
            html_preview_grants: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            local_file_preview_grants: Arc::new(std::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
            fast_tools_grants: Default::default(),
            mcp_hub: Default::default(),
            economy: Default::default(),
            quit: Default::default(),
            github: Default::default(),
            claude_processes: Default::default(),
            connector_bridge: Default::default(),
            mcp_oauth: Default::default(),
            connector_desktop: None,
            browser_relay: Default::default(),
            computer: Default::default(),
        }
    }

    /// Backfills shipped keybindings into the user's file and publishes `configUpdated`
    /// whenever the file changes outside the server (another editor, a synced copy).
    /// Probes provider CLIs and detects editors off the request path at startup,
    /// so the first `server.getConfig` does not wait on CLI spawns.
    pub fn warm_config_caches(&self) {
        let state = self.clone();
        tokio::task::spawn_blocking(move || {
            let _ = crate::rpc::server_and_provider::build_config_payload(&state);
        });
    }

    /// Stops every running agent and its commands, before this process ends.
    pub fn stop_agents(&self) {
        self.economy.stop_agents();
    }

    /// Stops the MCP servers the agents share, before this process ends.
    pub async fn stop_shared_mcp_servers(&self) {
        self.mcp_hub.stop_all().await;
    }

    pub fn start_keybindings_runtime(&self) {
        if let Err(error) = self.keybindings.sync_defaults_on_startup() {
            tracing::warn!(error = %error.message(), "keybindings startup sync failed");
        }
        let state = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                let runtime = state.keybindings.clone();
                let changed = tokio::task::spawn_blocking(move || runtime.poll_external_change())
                    .await
                    .ok()
                    .flatten();
                if let Some(snapshot) = changed {
                    crate::rpc::server_and_provider::publish_keybindings_changed(&state, &snapshot);
                }
            }
        });
    }
}

pub fn build_router(state: AppState) -> Router {
    let standalone = state.upstream_url.is_none();
    let shared = Arc::new(state);
    // The `/api/rust/*` routes are internal/diagnostic: they read workspaces and dispatch
    // commands without client scoping, so they demand the same auth as every other route and
    // are refused outright on a server shared by several desktops.
    let rust_routes = Router::new()
        .route("/api/rust/health", get(rust_health_handler))
        .route(
            "/api/rust/workspace/list",
            get(workspace::list_workspace_handler),
        )
        .route(
            "/api/rust/workspace/read",
            get(workspace::read_workspace_handler),
        )
        .route("/api/rust/git/status", get(git_routes::git_status_handler))
        .route(
            "/api/rust/git/branches",
            get(git_routes::git_branches_handler),
        )
        .route(
            "/api/rust/db/projects",
            get(db_routes::list_projects_handler),
        )
        .route("/api/rust/db/threads", get(db_routes::list_threads_handler))
        .route("/api/rust/db/todos", get(db_routes::list_todos_handler))
        .route("/api/rust/db/flows", get(db_routes::list_flows_handler))
        .route(
            "/api/rust/db/automations",
            get(db_routes::list_automations_handler),
        )
        .route(
            "/api/rust/orchestration/dispatch",
            post(orchestration_routes::dispatch_command_handler),
        )
        .route(
            "/api/rust/orchestration/snapshot",
            get(orchestration_routes::snapshot_handler),
        )
        .route(
            "/api/rust/flows/validate",
            post(orchestration_routes::validate_flow_handler),
        )
        .route(
            "/api/rust/threads/turn/stream",
            post(orchestration_routes::stream_turn_handler),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            shared.clone(),
            guard_internal_rust_routes,
        ));
    let mut router = Router::new()
        .route("/health", get(health_handler))
        .merge(rust_routes);

    if standalone {
        router = router
            .route(
                "/ws/negotiate",
                get(http_native::get_ws_negotiate).options(http_native::options_cors_preflight),
            )
            .route(
                "/api/auth/session",
                get(auth::get_session).options(http_native::options_cors_preflight),
            )
            .route(
                "/api/auth/bootstrap",
                post(auth::post_bootstrap).options(http_native::options_cors_preflight),
            )
            .route(
                "/api/auth/bootstrap/bearer",
                post(auth::post_bootstrap_bearer).options(http_native::options_cors_preflight),
            )
            .route(
                "/api/auth/pairing-token",
                post(auth::post_pairing_token).options(http_native::options_cors_preflight),
            )
            .route(
                "/api/auth/ws-token",
                post(auth::post_ws_token).options(http_native::options_cors_preflight),
            )
            .route(
                "/api/auth/logout",
                post(auth::post_logout).options(http_native::options_cors_preflight),
            )
            .route(
                "/api/auth/pairing-links",
                get(auth::get_pairing_links).options(http_native::options_cors_preflight),
            )
            .route(
                "/api/auth/pairing-links/revoke",
                post(auth::post_revoke_pairing_link).options(http_native::options_cors_preflight),
            )
            .route(
                "/api/auth/clients",
                get(auth::get_clients).options(http_native::options_cors_preflight),
            )
            .route(
                "/api/auth/clients/revoke",
                post(auth::post_revoke_client).options(http_native::options_cors_preflight),
            )
            .route(
                "/api/auth/clients/revoke-others",
                post(auth::post_revoke_other_clients).options(http_native::options_cors_preflight),
            )
            .route(
                "/api/workspace/upload",
                post(http_native::post_workspace_upload)
                    .options(http_native::options_cors_preflight)
                    .layer(axum::extract::DefaultBodyLimit::max(256 * 1024 * 1024)),
            )
            .route(
                "/api/terminal/image",
                post(http_native::post_terminal_image)
                    .options(http_native::options_cors_preflight)
                    .layer(axum::extract::DefaultBodyLimit::max(
                        http_native::MAX_TERMINAL_IMAGE_BYTES,
                    )),
            )
            .route(
                "/api/workspace/download",
                get(http_native::get_workspace_download),
            )
            .route("/api/local-image", get(http_native::get_local_image))
            .route(
                "/api/attachments/upload",
                post(http_native::post_attachment_upload)
                    .options(http_native::options_cors_preflight)
                    .layer(axum::extract::DefaultBodyLimit::max(
                        http_native::MAX_ATTACHMENT_FILE_BYTES,
                    )),
            )
            .route(
                "/api/attachments/cancel",
                post(http_native::post_attachment_cancel)
                    .options(http_native::options_cors_preflight),
            )
            .route("/api/attachments/{*path}", get(http_native::get_attachment))
            .route("/attachments/{*path}", get(http_native::get_attachment))
            .route(
                "/api/desktop/shutdown",
                post(http_native::post_desktop_shutdown),
            )
            .route(
                "/api/html-preview/{*path}",
                get(http_native::get_html_preview),
            )
            .route(
                "/api/project-favicon",
                get(http_native::get_project_favicon),
            )
            .route("/api/site-favicon", get(http_native::get_site_favicon))
            .route(
                "/api/library/upload",
                post(http_native::post_library_upload)
                    .options(http_native::options_cors_preflight)
                    .layer(axum::extract::DefaultBodyLimit::max(25 * 1024 * 1024)),
            )
            .route("/api/thread-export", get(http_native::get_thread_export))
            .route("/api/editor-icon", get(http_native::get_editor_icon))
            .route(
                "/api/voice/transcribe",
                post(http_native::post_voice_transcribe)
                    .options(http_native::options_cors_preflight)
                    .layer(axum::extract::DefaultBodyLimit::max(10 * 1024 * 1024)),
            )
            .route(
                "/api/remote-ssh/state",
                get(http_native::get_remote_ssh_state),
            )
            .route(
                "/api/lan-relay/session",
                get(http_native::get_lan_relay_session),
            )
            .route(
                "/api/mcp/connectors/{id}",
                post(rpc::server_and_provider::mcp::forward)
                    .delete(rpc::server_and_provider::mcp::forward)
                    .layer(axum::extract::DefaultBodyLimit::max(1024 * 1024)),
            )
            .route(
                "/oauth/mcp/callback",
                get(rpc::server_and_provider::mcp::oauth::callback),
            )
            .route("/mcp", post(fast_tools_mcp::post_mcp_fast_tools))
            .route(
                "/mcp/external",
                post(external_mcp_http::post)
                    .get(external_mcp_http::method_not_allowed)
                    .delete(external_mcp_http::method_not_allowed),
            )
            .route(
                external_mcp_runtime::CHALLENGE_PATH,
                post(external_mcp_http::runtime_challenge),
            );
    }

    router.fallback(proxy_fallback).with_state(shared)
}

async fn guard_internal_rust_routes(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if state.config.client_scoped {
        return (
            axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "error": "This is only available to the server's owner." })),
        )
            .into_response();
    }
    if auth::should_reject_untrusted_host(request.headers(), &state.config) {
        return (
            axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "error": "Untrusted Host header." })),
        )
            .into_response();
    }
    if state.config.requires_auth()
        && auth::authenticate_request(&state, request.headers(), request.uri().query()).is_none()
    {
        return (
            axum::http::StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "Unauthorized" })),
        )
            .into_response();
    }
    next.run(request).await
}

async fn rust_health_handler(State(state): State<Arc<AppState>>) -> Json<HealthResponse> {
    Json(HealthResponse {
        ok: true,
        runtime: "rust".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        upstream: state.upstream_url.clone(),
    })
}

/// Keeps full wire compatibility with Saint's `/health` readiness contract
/// (`status: "ok"`, `startupReady`, `pushBusReady`, `projection`, etc.) while
/// annotating `frontDoor: "rust"`.
async fn health_handler(State(state): State<Arc<AppState>>) -> Response {
    if let Some(upstream) = state.upstream_url.as_deref() {
        let url = format!("{upstream}/health");
        match state.http_client.get(&url).send().await {
            Ok(resp) => {
                let status = resp.status();
                if let Ok(mut body) = resp.json::<serde_json::Value>().await {
                    if let Some(obj) = body.as_object_mut() {
                        obj.insert(
                            "frontDoor".to_string(),
                            serde_json::Value::String("rust".to_string()),
                        );
                    }
                    return (status, Json(body)).into_response();
                }
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(serde_json::json!({ "status": "error", "error": "Invalid upstream /health JSON" })),
                )
                    .into_response();
            }
            Err(err) => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(serde_json::json!({
                        "status": "starting",
                        "frontDoor": "rust",
                        "startupReady": false,
                        "error": format!("Upstream not ready: {err}")
                    })),
                )
                    .into_response();
            }
        }
    }

    Json(serde_json::json!({
        "status": "ok",
        "ok": true,
        "runtime": "rust",
        "frontDoor": "rust",
        "version": env!("CARGO_PKG_VERSION"),
        // A desktop that updated leaves a host's older server running while this is true.
        "busy": idle_exit::running_work(&state).await.is_some(),
        "startupReady": true,
        "pushBusReady": true,
        "keybindingsReady": true,
        "terminalSubscriptionsReady": true,
        "orchestrationSubscriptionsReady": true
    }))
    .into_response()
}

async fn proxy_fallback(State(state): State<Arc<AppState>>, req: Request) -> Response {
    // Handle WebSocket upgrades on ANY path (`/`, `/ws`, `/ws/bootstrap`, `/ws/feature`, etc.)
    if ws_proxy::is_websocket_upgrade(req.headers()) {
        let (mut parts, _body) = req.into_parts();
        let uri = parts.uri.clone();
        let headers = parts.headers.clone();
        return match WebSocketUpgrade::from_request_parts(&mut parts, &state).await {
            Ok(ws) => {
                if state.upstream_url.is_some() {
                    ws_proxy::handle_ws_upgrade(ws, uri, headers, state).await
                } else if uri.path() == "/ws/computer-frames" {
                    computer::live::upgrade(ws, &uri, &headers, state)
                } else if uri.path() == "/ws/bootstrap" {
                    rpc_ws::handle_native_ws_bootstrap(ws, headers, state).await
                } else if matches!(uri.path(), "/" | "/ws" | "/ws/feature") {
                    rpc_ws::handle_native_ws_feature(ws, uri, headers, state).await
                } else {
                    (
                        StatusCode::NOT_FOUND,
                        Json(serde_json::json!({ "error": "Unknown WebSocket endpoint.", "path": uri.path() })),
                    )
                        .into_response()
                }
            }
            Err(rejection) => rejection.into_response(),
        };
    }

    let Some(upstream) = state.upstream_url.as_deref() else {
        if req.method() == axum::http::Method::GET || req.method() == axum::http::Method::HEAD {
            return http_native::serve_static_or_spa(&state, req.uri().path(), req.headers()).await;
        }
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": "not_found",
                "message": format!("Route not found: {} {}", req.method(), req.uri().path())
            })),
        )
            .into_response();
    };

    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    let target_url = format!("{upstream}{path_and_query}");
    let method = req.method().clone();
    let headers = req.headers().clone();

    let mut outbound = state.http_client.request(method, &target_url);
    for (name, value) in &headers {
        let name_str = name.as_str();
        if is_hop_by_hop(name_str) {
            continue;
        }
        outbound = outbound.header(name, value);
    }
    if let Some(host_hdr) = headers.get("host") {
        if !headers.contains_key("x-forwarded-host") {
            outbound = outbound.header("x-forwarded-host", host_hdr);
        }
    }

    // Stream request body directly to upstream (supports large uploads without buffering)
    let body_stream = req.into_body().into_data_stream();
    outbound = outbound.body(reqwest::Body::wrap_stream(body_stream));

    match outbound.send().await {
        Ok(resp) => {
            let status = resp.status();
            let resp_headers = resp.headers().clone();
            let mut builder = Response::builder().status(status);
            for (name, value) in &resp_headers {
                if is_hop_by_hop(name.as_str()) {
                    continue;
                }
                if let (Ok(hn), Ok(hv)) = (
                    HeaderName::from_bytes(name.as_str().as_bytes()),
                    HeaderValue::from_bytes(value.as_bytes()),
                ) {
                    builder = builder.header(hn, hv);
                }
            }
            // Stream response body directly to client (supports SSE, zip downloads, attachments)
            builder
                .body(Body::from_stream(resp.bytes_stream()))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            format!("Upstream server unreachable: {err}"),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn internal_rust_routes_require_auth_and_refuse_shared_servers() {
        async fn status_for(state: AppState, path: &str) -> reqwest::StatusCode {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("addr");
            let app = build_router(state);
            let server = tokio::spawn(async move {
                axum::serve(listener, app).await.expect("serve");
            });
            let status = reqwest::get(format!("http://{addr}{path}"))
                .await
                .expect("request")
                .status();
            server.abort();
            status
        }

        let mut token_state = AppState::new(None);
        Arc::make_mut(&mut token_state.config).auth_token = Some("secret-token".into());
        for path in [
            "/api/rust/workspace/list?path=.",
            "/api/rust/orchestration/snapshot",
        ] {
            assert_eq!(status_for(token_state.clone(), path).await, 401, "{path}");
        }

        let mut shared_state = AppState::new(None);
        Arc::make_mut(&mut shared_state.config).client_scoped = true;
        assert_eq!(status_for(shared_state, "/api/rust/db/projects").await, 403);

        // A plain loopback desktop server keeps them open.
        assert_eq!(
            status_for(AppState::new(None), "/api/rust/health").await,
            200
        );
    }

    #[tokio::test]
    async fn health_returns_rust_runtime() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let app = build_router(AppState::new(None));
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });

        let rust_health: HealthResponse = reqwest::get(format!("http://{addr}/api/rust/health"))
            .await
            .expect("get /api/rust/health")
            .json()
            .await
            .expect("json");
        assert!(rust_health.ok);
        assert_eq!(rust_health.runtime, "rust");
        assert_eq!(rust_health.upstream, None);

        let compat_health: serde_json::Value = reqwest::get(format!("http://{addr}/health"))
            .await
            .expect("get /health")
            .json()
            .await
            .expect("json");
        assert_eq!(compat_health["status"], "ok");
        assert_eq!(compat_health["startupReady"], true);
        assert_eq!(compat_health["frontDoor"], "rust");

        server.abort();
    }

    #[tokio::test]
    async fn proxies_unmigrated_routes_to_upstream() {
        let upstream_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let upstream_addr = upstream_listener.local_addr().expect("addr");
        let upstream_app = Router::new().route("/api/ping", get(|| async { "pong-from-bun" }));
        let upstream_server = tokio::spawn(async move {
            axum::serve(upstream_listener, upstream_app)
                .await
                .expect("serve upstream");
        });

        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let proxy_addr = proxy_listener.local_addr().expect("addr");
        let proxy_app = build_router(AppState::new(Some(format!("http://{upstream_addr}"))));
        let proxy_server = tokio::spawn(async move {
            axum::serve(proxy_listener, proxy_app)
                .await
                .expect("serve proxy");
        });

        let body = reqwest::get(format!("http://{proxy_addr}/api/ping"))
            .await
            .expect("get /api/ping")
            .text()
            .await
            .expect("text");
        assert_eq!(body, "pong-from-bun");

        proxy_server.abort();
        upstream_server.abort();
    }

    #[tokio::test]
    async fn proxies_websocket_messages_bidirectionally_on_any_path_with_headers() {
        use axum::http::HeaderMap;
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::{
            connect_async,
            tungstenite::{client::IntoClientRequest, Message as TungMessage},
        };

        let upstream_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let upstream_addr = upstream_listener.local_addr().expect("addr");
        let upstream_app = Router::new().route(
            "/ws/bootstrap",
            get(|headers: HeaderMap, ws: WebSocketUpgrade| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("missing")
                    .to_string();
                ws.on_upgrade(move |mut socket| async move {
                    while let Some(Ok(msg)) = socket.recv().await {
                        if let axum::extract::ws::Message::Text(text) = msg {
                            let _ = socket
                                .send(axum::extract::ws::Message::Text(
                                    format!("echo:{auth}:{text}").into(),
                                ))
                                .await;
                        }
                    }
                })
            }),
        );
        let upstream_server = tokio::spawn(async move {
            axum::serve(upstream_listener, upstream_app)
                .await
                .expect("serve upstream ws");
        });

        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let proxy_addr = proxy_listener.local_addr().expect("addr");
        let proxy_app = build_router(AppState::new(Some(format!("http://{upstream_addr}"))));
        let proxy_server = tokio::spawn(async move {
            axum::serve(proxy_listener, proxy_app)
                .await
                .expect("serve proxy ws");
        });

        let mut req = format!("ws://{proxy_addr}/ws/bootstrap?token=abc")
            .into_client_request()
            .expect("req");
        req.headers_mut()
            .insert("authorization", HeaderValue::from_static("Bearer secret-1"));

        let (mut client, _) = connect_async(req).await.expect("connect ws");
        client
            .send(TungMessage::Text("hello-saint".into()))
            .await
            .expect("send");
        let reply = client.next().await.expect("reply").expect("ok");
        assert_eq!(
            reply,
            TungMessage::Text("echo:Bearer secret-1:hello-saint".into())
        );

        proxy_server.abort();
        upstream_server.abort();
    }

    #[tokio::test]
    async fn propagates_upstream_http_426_on_ws_handshake_rejection() {
        use tokio_tungstenite::{connect_async, tungstenite::Error as TungError};

        let upstream_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let upstream_addr = upstream_listener.local_addr().expect("addr");
        let upstream_app = Router::new().route(
            "/ws",
            get(|| async { (StatusCode::UPGRADE_REQUIRED, "negotiation required") }),
        );
        let upstream_server = tokio::spawn(async move {
            axum::serve(upstream_listener, upstream_app)
                .await
                .expect("serve upstream");
        });

        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let proxy_addr = proxy_listener.local_addr().expect("addr");
        let proxy_app = build_router(AppState::new(Some(format!("http://{upstream_addr}"))));
        let proxy_server = tokio::spawn(async move {
            axum::serve(proxy_listener, proxy_app)
                .await
                .expect("serve proxy");
        });

        let err = connect_async(format!("ws://{proxy_addr}/ws"))
            .await
            .expect_err("expected 426 rejection");
        match err {
            TungError::Http(resp) => assert_eq!(resp.status().as_u16(), 426),
            other => panic!("expected HTTP 426 error, got {other:?}"),
        }

        proxy_server.abort();
        upstream_server.abort();
    }

    #[tokio::test]
    async fn workspace_endpoints_list_read_and_block_traversal() {
        let dir = std::env::temp_dir().join(format!("saint-rust-ws-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("hello.txt"), "rust-native-read").expect("write");

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let app = build_router(AppState::new(None));
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });

        let root_str = dir.to_string_lossy().to_string();
        let client = reqwest::Client::new();
        let list_resp: workspace::WorkspaceListResponse = client
            .get(format!("http://{addr}/api/rust/workspace/list"))
            .query(&[("root", root_str.as_str())])
            .send()
            .await
            .expect("list")
            .json()
            .await
            .expect("list json");
        assert_eq!(list_resp.entries.len(), 1);
        assert_eq!(list_resp.entries[0].name, "hello.txt");

        let read_resp: workspace::WorkspaceReadResponse = client
            .get(format!("http://{addr}/api/rust/workspace/read"))
            .query(&[("root", root_str.as_str()), ("path", "hello.txt")])
            .send()
            .await
            .expect("read")
            .json()
            .await
            .expect("read json");
        assert_eq!(read_resp.content, "rust-native-read");

        let traversal = client
            .get(format!("http://{addr}/api/rust/workspace/read"))
            .query(&[("root", root_str.as_str()), ("path", "../../etc/passwd")])
            .send()
            .await
            .expect("traversal");
        assert_eq!(traversal.status(), StatusCode::BAD_REQUEST);

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn orchestration_dispatch_enforces_effort_and_updates_snapshot() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let app = build_router(AppState::new(None));
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });

        let client = reqwest::Client::new();
        let url = format!("http://{addr}/api/rust/orchestration/dispatch");

        let p_resp = client
            .post(&url)
            .json(&serde_json::json!({
                "type": "project.create",
                "project_id": "p-rust",
                "title": "Saint",
                "workspace_root": "/repo",
                "created_at": "2026-01-01T00:00:00Z"
            }))
            .send()
            .await
            .expect("create project");
        assert_eq!(p_resp.status(), StatusCode::OK);

        let bad_thread = client
            .post(&url)
            .json(&serde_json::json!({
                "type": "thread.create",
                "thread_id": "t-bad",
                "project_id": "p-rust",
                "title": "No effort",
                "model_selection": { "provider": "codex", "model": "gpt-5.4" },
                "runtime_mode": "approval-required",
                "created_at": "2026-01-01T00:00:01Z"
            }))
            .send()
            .await
            .expect("bad thread");
        assert_eq!(bad_thread.status(), StatusCode::BAD_REQUEST);

        let ok_thread = client
            .post(&url)
            .json(&serde_json::json!({
                "type": "thread.create",
                "thread_id": "t-ok",
                "project_id": "p-rust",
                "title": "With effort",
                "model_selection": {
                    "provider": "codex",
                    "model": "gpt-5.4",
                    "options": { "reasoningEffort": "high" }
                },
                "runtime_mode": "approval-required",
                "created_at": "2026-01-01T00:00:02Z"
            }))
            .send()
            .await
            .expect("ok thread");
        assert_eq!(ok_thread.status(), StatusCode::OK);

        server.abort();
    }

    #[tokio::test]
    async fn persists_orchestration_events_to_sqlite_and_validates_flow_dag() {
        let db_file =
            std::env::temp_dir().join(format!("saint-rust-orch-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&db_file);
        {
            let store = saint_sqlite::SqliteStore::open(&db_file).expect("open db");
            store
                .connection()
                .execute_batch(
                    "CREATE TABLE orchestration_events (
                      sequence INTEGER PRIMARY KEY AUTOINCREMENT,
                      event_id TEXT NOT NULL UNIQUE,
                      aggregate_kind TEXT NOT NULL,
                      stream_id TEXT NOT NULL,
                      stream_version INTEGER NOT NULL,
                      event_type TEXT NOT NULL,
                      occurred_at TEXT NOT NULL,
                      command_id TEXT,
                      causation_event_id TEXT,
                      correlation_id TEXT,
                      actor_kind TEXT NOT NULL,
                      payload_json TEXT NOT NULL,
                      metadata_json TEXT NOT NULL
                    );",
                )
                .expect("create table");
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let app = build_router(AppState::with_db(None, Some(db_file.clone())));
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });

        let client = reqwest::Client::new();
        let dispatch = client
            .post(format!("http://{addr}/api/rust/orchestration/dispatch"))
            .json(&serde_json::json!({
                "type": "project.create",
                "project_id": "p-sqlite",
                "title": "Persisted",
                "workspace_root": "/repo",
                "created_at": "2026-01-01T00:00:00Z"
            }))
            .send()
            .await
            .expect("dispatch");
        assert_eq!(dispatch.status(), StatusCode::OK);

        let verify_store = saint_sqlite::SqliteStore::open_read_only(&db_file).expect("reopen");
        assert_eq!(verify_store.orchestration_event_count().expect("count"), 1);

        let flow_resp = client
            .post(format!("http://{addr}/api/rust/flows/validate"))
            .json(&serde_json::json!({
                "name": "Check",
                "nodes": [
                    { "id": "a", "role": "Plan", "prompt": "Plan" },
                    { "id": "b", "role": "Run", "prompt": "Run" }
                ],
                "edges": [{ "from": "a", "to": "b" }],
                "defaultModelSelection": {
                    "provider": "claudeAgent",
                    "model": "claude-opus-4-8",
                    "options": { "effort": "auto" }
                }
            }))
            .send()
            .await
            .expect("flow validate");
        assert_eq!(flow_resp.status(), StatusCode::OK);

        let replayed = AppState::with_db(None, Some(db_file.clone()));
        let replayed_snap = replayed.orchestration.lock().await;
        assert!(replayed_snap.projects.contains_key("p-sqlite"));

        server.abort();
        let _ = std::fs::remove_file(&db_file);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn streams_provider_events_over_sse() {
        let mut registry = ProviderRegistry::default();
        let script = r#"echo '{"type":"assistant","message":{"content":[{"type":"text","text":"sse-ok"}]}}'; echo '{"type":"result","is_error":false}'"#;
        registry.register(Arc::new(
            saint_providers::claude::ClaudeCliAdapter::with_args(
                "sh",
                vec!["-c".to_string(), script.to_string()],
            ),
        ));
        let mut state = AppState::new(None);
        state.providers = Arc::new(registry);

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let app = build_router(state);
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });

        let client = reqwest::Client::new();
        let resp = client
            .post(format!("http://{addr}/api/rust/threads/turn/stream"))
            .json(&serde_json::json!({
                "threadId": "t-sse",
                "turnId": "turn-sse",
                "cwd": std::env::temp_dir().to_string_lossy(),
                "prompt": "Hi",
                "modelSelection": {
                    "provider": "claudeAgent",
                    "model": "claude-opus-4-8",
                    "options": { "effort": "auto" }
                },
                "runtimeMode": "auto"
            }))
            .send()
            .await
            .expect("sse post");
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.text().await.expect("sse body");
        assert!(body.contains("sse-ok"));
        assert!(body.contains("turnCompleted"));

        server.abort();
    }

    #[tokio::test]
    async fn preserves_client_host_header_on_http_and_ws_proxy() {
        use axum::{extract::ws::WebSocketUpgrade, http::HeaderMap};
        use tokio_tungstenite::{connect_async, tungstenite::client::IntoClientRequest};

        let upstream_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind upstream");
        let upstream_addr = upstream_listener.local_addr().expect("upstream addr");
        let upstream_app = Router::new()
            .route(
                "/api/check-origin",
                axum::routing::post(|headers: HeaderMap| async move {
                    let host = headers
                        .get("host")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let origin = headers
                        .get("origin")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    if origin == format!("http://{host}") {
                        (StatusCode::OK, host)
                    } else {
                        (
                            StatusCode::FORBIDDEN,
                            format!("origin={origin} host={host}"),
                        )
                    }
                }),
            )
            .route(
                "/ws",
                get(|headers: HeaderMap, ws: WebSocketUpgrade| async move {
                    let host = headers
                        .get("host")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let origin = headers
                        .get("origin")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    if origin != format!("http://{host}") {
                        return StatusCode::FORBIDDEN.into_response();
                    }
                    ws.on_upgrade(|_| async {})
                }),
            );
        let upstream_server = tokio::spawn(async move {
            axum::serve(upstream_listener, upstream_app)
                .await
                .expect("serve upstream");
        });

        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
        let proxy_addr = proxy_listener.local_addr().expect("proxy addr");
        let proxy_app = build_router(AppState::new(Some(format!("http://{upstream_addr}"))));
        let proxy_server = tokio::spawn(async move {
            axum::serve(proxy_listener, proxy_app)
                .await
                .expect("serve proxy");
        });

        let client = reqwest::Client::new();
        let http_resp = client
            .post(format!("http://{proxy_addr}/api/check-origin"))
            .header("origin", format!("http://{proxy_addr}"))
            .send()
            .await
            .expect("post /api/check-origin");
        assert_eq!(http_resp.status(), StatusCode::OK);
        assert_eq!(
            http_resp.text().await.expect("body"),
            proxy_addr.to_string()
        );

        let mut ws_req = format!("ws://{proxy_addr}/ws")
            .into_client_request()
            .expect("ws req");
        ws_req.headers_mut().insert(
            HeaderName::from_static("origin"),
            HeaderValue::from_str(&format!("http://{proxy_addr}")).expect("origin hdr"),
        );
        let (_socket, ws_resp) = connect_async(ws_req).await.expect("ws same-origin ok");
        assert_eq!(ws_resp.status().as_u16(), 101);

        proxy_server.abort();
        upstream_server.abort();
    }
}
