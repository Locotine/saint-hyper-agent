//! Saint Rust server — Phase 0 Strangler Fig front-door.
//!
//! Serves native Rust routes (starting with `/health`) and forwards unmigrated
//! HTTP routes to the legacy Bun `apps/server` upstream when configured.

use std::sync::Arc;

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use reqwest::Client;
use saint_contracts::HealthResponse;

const MAX_PROXY_BODY_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone)]
pub struct AppState {
    pub upstream_url: Option<String>,
    pub http_client: Client,
}

impl AppState {
    pub fn new(upstream_url: Option<String>) -> Self {
        Self {
            upstream_url: upstream_url.map(|u| u.trim_end_matches('/').to_string()),
            http_client: Client::new(),
        }
    }
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health_handler))
        .fallback(proxy_fallback)
        .with_state(Arc::new(state))
}

async fn health_handler(State(state): State<Arc<AppState>>) -> Json<HealthResponse> {
    Json(HealthResponse {
        ok: true,
        runtime: "rust".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        upstream: state.upstream_url.clone(),
    })
}

async fn proxy_fallback(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let Some(upstream) = state.upstream_url.as_deref() else {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(serde_json::json!({
                "error": "route_not_migrated",
                "message": "This route is not yet migrated to saint-server (Rust) and no upstream Bun server is configured."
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

    let body_bytes = match to_bytes(req.into_body(), MAX_PROXY_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("Failed to read request body: {err}"),
            )
                .into_response();
        }
    };

    let mut outbound = state.http_client.request(method, &target_url);
    for (name, value) in &headers {
        if name.as_str().eq_ignore_ascii_case("host") {
            continue;
        }
        outbound = outbound.header(name, value);
    }
    if !body_bytes.is_empty() {
        outbound = outbound.body(body_bytes);
    }

    match outbound.send().await {
        Ok(resp) => {
            let status = resp.status();
            let resp_headers = resp.headers().clone();
            let bytes = match resp.bytes().await {
                Ok(b) => b,
                Err(err) => {
                    return (
                        StatusCode::BAD_GATEWAY,
                        format!("Failed to read upstream response: {err}"),
                    )
                        .into_response();
                }
            };
            let mut builder = Response::builder().status(status);
            for (name, value) in &resp_headers {
                if let (Ok(hn), Ok(hv)) = (
                    HeaderName::from_bytes(name.as_str().as_bytes()),
                    HeaderValue::from_bytes(value.as_bytes()),
                ) {
                    builder = builder.header(hn, hv);
                }
            }
            builder
                .body(Body::from(bytes))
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
    async fn health_returns_rust_runtime() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let app = build_router(AppState::new(None));
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });

        let resp: HealthResponse = reqwest::get(format!("http://{addr}/health"))
            .await
            .expect("get /health")
            .json()
            .await
            .expect("json");
        assert!(resp.ok);
        assert_eq!(resp.runtime, "rust");
        assert_eq!(resp.upstream, None);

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
}
