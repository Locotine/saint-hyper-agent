use std::net::SocketAddr;

use saint_server::{AppState, auth, build_router, config::ServerConfig};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let config = ServerConfig::from_env_and_args();
    let addr: SocketAddr = format!("{}:{}", config.host, config.port)
        .parse()
        .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], config.port)));
    let listener = TcpListener::bind(addr).await.expect("bind tcp listener");
    let local_addr = listener.local_addr().unwrap_or(addr);

    let mode_label = if config.upstream_url.is_some() {
        "proxy"
    } else {
        "standalone-native"
    };
    let state = AppState::from_config(config.clone());
    let terminal_for_shutdown = state.terminal.clone();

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

    let app = build_router(state);
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .expect("axum serve");

    terminal_for_shutdown.close_all();
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("saint-server shutting down");
}
