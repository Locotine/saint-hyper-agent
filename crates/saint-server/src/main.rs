use std::net::SocketAddr;

use saint_server::{auth, build_router, config::ServerConfig, AppState};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if saint_server::gateway_stdio_proxy::is_proxy_command(&args) {
        std::process::exit(saint_server::gateway_stdio_proxy::run().await);
    }
    if let Some(status) = saint_server::cyber_security::run_relay(&args).await {
        std::process::exit(status);
    }
    if let Some(command) =
        saint_server::external_mcp_bridge::parse_cli(&std::env::args().skip(1).collect::<Vec<_>>())
    {
        let status = match command {
            Ok(cmd) => saint_server::external_mcp_bridge::run(cmd).await,
            Err(err) => {
                eprintln!("{err}");
                2
            }
        };
        std::process::exit(status);
    }
    saint_server::path_env::hydrate_process_path();

    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    // Every process the server starts dies with it, however it exits, so provider CLIs never
    // keep holding a workspace directory (EPERM on delete in Windows).
    if cfg!(windows) && !saint_providers::process_tree::contain_current_process() {
        tracing::warn!(
            "Could not contain child processes in a job; orphans may outlive the server"
        );
    }

    let mut config = ServerConfig::from_env_and_args();
    let addr = config
        .host
        .trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .map(|ip| SocketAddr::new(ip, config.port))
        .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], config.port)));
    let listener = TcpListener::bind(addr).await.expect("bind tcp listener");
    let local_addr = listener.local_addr().unwrap_or(addr);
    config.port = local_addr.port();

    let mode_label = if config.upstream_url.is_some() {
        "proxy"
    } else {
        "standalone-native"
    };
    let state = AppState::from_config(config.clone());
    if config.upstream_url.is_none() && state.db.is_none() {
        tracing::error!("Cannot start without the persistent database");
        std::process::exit(1);
    }
    let terminal_for_shutdown = state.terminal.clone();
    let dev_servers_for_shutdown = state.dev_servers.clone();
    let gitlab_auth_for_shutdown = state.gitlab_auth.clone();
    let state_for_shutdown = state.clone();
    if config.upstream_url.is_none() {
        if let Some(db) = &state.db {
            saint_server::rpc::orchestration::startup_recovery::settle_previous_process(&state)
                .expect("failed to settle what the previous server left open");
            let db = db.lock().expect("database lock poisoned");
            if let Err(error) = db.prune_settled_runtime_turns() {
                tracing::warn!(%error, "Could not prune the provider runtime journal");
            }
        }
        state.start_keep_awake();
        saint_server::rpc::orchestration::resume_after_quit(&state).await;
        saint_server::rpc::orchestration::goals::resume_after_start(&state);
        state.start_keybindings_runtime();
        state.warm_config_caches();
        saint_server::attachment_cleanup::spawn(state.clone());
        saint_server::pr_auto_fix::spawn_pr_auto_fix_watcher(state.clone());
        saint_server::rpc::features::spawn_automation_scheduler(state.clone());
        saint_server::rpc::orchestration::startup_recovery::spawn_stuck_thread_watcher(
            state.clone(),
        );
        saint_server::rpc::orchestration::sidechat::spawn_sidechat_expiry_reactor(state.clone());
        saint_server::rpc::orchestration::thread_snooze::spawn_thread_snooze_reactor(state.clone());
        saint_server::economy::spawn(state.clone());
        saint_server::runtime_monitor::ensure_started();
        // Paired MCP clients find this server through the file.
        if let Err(error) = saint_server::external_mcp_runtime::persist(&config) {
            tracing::warn!(%error, "External MCP clients cannot find this server");
        }
    }

    if config.upstream_url.is_none() {
        if let Some(pairing_url) = auth::issue_startup_pairing_url(&state) {
            tracing::info!(%pairing_url, "Remote access requires an authenticated owner session");
            println!("pairingUrl={pairing_url}");
        }
    }

    tracing::info!(
        addr = %local_addr,
        mode = mode_label,
        db_path = %config.db_path.display(),
        static_dir = %config.static_dir.display(),
        auth_enabled = config.requires_auth(),
        "Saint running (saint-server Rust)"
    );

    let state_for_idle = state.clone();
    let app = build_router(state);
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal(state_for_idle))
        .await
        .expect("axum serve");
    if config.upstream_url.is_none() {
        saint_server::external_mcp_runtime::clear(&config);
    }

    dev_servers_for_shutdown.lock().await.clear();
    gitlab_auth_for_shutdown.dispose_all().await;
    state_for_shutdown.stop_shared_mcp_servers().await;
    terminal_for_shutdown.close_all();
}

async fn shutdown_signal(state: AppState) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    let parent_stdin_eof = async {
        let watch = std::env::var("SAINT_DESKTOP_PARENT_STDIN")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        if !watch {
            std::future::pending::<()>().await;
            return;
        }
        use tokio::io::AsyncReadExt;
        let mut stdin = tokio::io::stdin();
        let mut buf = [0u8; 64];
        loop {
            match stdin.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    };

    let idle_exit = async move {
        let idle_ms = std::env::var("SAINT_IDLE_EXIT_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&ms| ms > 0);
        let Some(idle_ms) = idle_ms else {
            std::future::pending::<()>().await;
            return;
        };
        let idle_dur = std::time::Duration::from_millis(idle_ms);
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(10));
        loop {
            interval.tick().await;
            let active = state
                .active_ws_connections
                .load(std::sync::atomic::Ordering::SeqCst);
            if active > 0 {
                continue;
            }
            let elapsed = state
                .last_ws_activity_at
                .lock()
                .map(|t| t.elapsed())
                .unwrap_or_default();
            if elapsed >= idle_dur {
                break;
            }
        }
    };

    tokio::select! {
        _ = ctrl_c => tracing::info!("saint-server received SIGINT"),
        _ = terminate => tracing::info!("saint-server received SIGTERM"),
        _ = parent_stdin_eof => tracing::info!("saint-server parent stdin closed; shutting down"),
        _ = idle_exit => tracing::info!("saint-server idle timeout reached with 0 active clients; shutting down"),
    }
}
