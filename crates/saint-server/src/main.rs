use std::net::SocketAddr;

use saint_server::{AppState, build_router};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let host = std::env::var("SAINT_RUST_SERVER_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    let port: u16 = std::env::var("SAINT_RUST_SERVER_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3774);
    let upstream_url = std::env::var("SAINT_RUST_UPSTREAM_URL")
        .ok()
        .filter(|v| !v.trim().is_empty());

    let addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .expect("valid SAINT_RUST_SERVER_HOST:SAINT_RUST_SERVER_PORT");
    let listener = TcpListener::bind(addr).await.expect("bind tcp listener");
    tracing::info!(%addr, ?upstream_url, "saint-server (Rust) listening");

    let app = build_router(AppState::new(upstream_url));
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .expect("axum serve");
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("saint-server shutting down");
}
