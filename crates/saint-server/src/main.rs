use std::net::SocketAddr;

use saint_server::{auth, build_router, config::ServerConfig, AppState};
use tokio::net::TcpListener;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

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
    match saint_server::config::check_args(&args) {
        Ok(None) => {}
        Ok(Some(answer)) => {
            println!("{answer}");
            return;
        }
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(2);
        }
    }
    saint_server::path_env::hydrate_process_path();

    // A log line that cannot be written is dropped. Reporting it would panic when a desktop app
    // that died took both pipes along, and the shutdown after it must still run.
    let lines = tracing_subscriber::fmt::layer().log_internal_errors(false);
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with(lines)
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
    // Held until the process ends.
    let _home = match &config.upstream_url {
        Some(_) => None,
        None => match saint_server::home_lock::acquire(&config.db_path, OLD_SERVER_LIMIT).await {
            Ok(lock) => Some(lock),
            Err(error) => {
                tracing::error!("{error}");
                std::process::exit(1);
            }
        },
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
        saint_server::rpc::projects_and_git::finish_handoffs(&std::sync::Arc::new(state.clone())).await;
        saint_server::rpc::orchestration::resume_after_quit(&state).await;
        saint_server::rpc::orchestration::startup_recovery::send_waiting_messages(&state).await;
        saint_server::rpc::orchestration::goals::resume_after_start(&state);
        state.start_keybindings_runtime();
        state.warm_config_caches();
        saint_server::attachment_cleanup::spawn(state.clone());
        saint_server::pr_auto_fix::spawn_pr_auto_fix_watcher(state.clone());
        saint_server::rpc::orchestration::idle_compaction::spawn(state.clone());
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
    let (closing, closed) = tokio::sync::oneshot::channel();
    let signal = async {
        shutdown_signal(state_for_idle).await;
        let _ = closing.send(());
    };
    let serving = axum::serve(listener, app).with_graceful_shutdown(signal);
    tokio::select! {
        served = serving => served.expect("axum serve"),
        // A connection that never ends must not keep the rest from being cleaned up.
        () = async {
            let _ = closed.await;
            tokio::time::sleep(CLOSE_LIMIT).await;
        } => {}
    }
    if config.upstream_url.is_none() {
        saint_server::external_mcp_runtime::clear(&config);
    }

    dev_servers_for_shutdown.lock().await.clear();
    gitlab_auth_for_shutdown.dispose_all().await;
    state_for_shutdown.stop_shared_mcp_servers().await;
    terminal_for_shutdown.close_all();
    // Returning would wait for the read of the desktop app's pipe, which may never end.
    std::process::exit(0);
}

/// How long a server that is being replaced gets to end.
const OLD_SERVER_LIMIT: std::time::Duration = std::time::Duration::from_secs(15);

/// How long open connections get to end. The desktop app waits four seconds in all.
const CLOSE_LIMIT: std::time::Duration = std::time::Duration::from_secs(1);

async fn shutdown_signal(state: AppState) {
    #[cfg(unix)]
    let hangup_ignored = {
        // SAFETY: it only reads the current action into a zeroed one of its own.
        let mut current: libc::sigaction = unsafe { std::mem::zeroed() };
        let read = unsafe { libc::sigaction(libc::SIGHUP, std::ptr::null(), &mut current) };
        read != 0 || current.sa_sigaction == libc::SIG_IGN
    };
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

    // Closing the terminal the server runs in. `nohup` ignores the signal, and must keep doing so.
    #[cfg(unix)]
    let hang_up = async {
        let kind = tokio::signal::unix::SignalKind::hangup();
        match tokio::signal::unix::signal(kind).ok().filter(|_| !hangup_ignored) {
            Some(mut signal) => {
                signal.recv().await;
            }
            None => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let hang_up = std::future::pending::<()>();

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

    let quit = state.quit.clone();
    let idle_exit = saint_server::idle_exit::wait(state.clone());

    tokio::select! {
        _ = ctrl_c => tracing::info!("saint-server received SIGINT"),
        _ = hang_up => tracing::info!("saint-server received SIGHUP"),
        _ = terminate => tracing::info!("saint-server received SIGTERM"),
        _ = parent_stdin_eof => tracing::info!("saint-server parent stdin closed; shutting down"),
        () = quit.notified() => tracing::info!("the desktop app asked saint-server to quit"),
        _ = idle_exit => tracing::info!("saint-server had no clients or work for a while; shutting down"),
    }
    // Now, not after the last connection closed: the desktop app does not wait that long.
    let _ = tokio::task::spawn_blocking(move || state.stop_agents()).await;
}
