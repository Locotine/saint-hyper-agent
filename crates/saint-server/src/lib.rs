//! Saint Rust server — Phase 0 Strangler Fig front-door.
//!
//! Serves native Rust routes (starting with `/health`) and forwards unmigrated
//! HTTP routes to the legacy Bun `apps/server` upstream when configured.

use std::path::PathBuf;
use std::sync::Arc;

pub mod db_routes;
pub mod git_routes;
pub mod orchestration_routes;
pub mod workspace;
pub mod ws_proxy;

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use reqwest::Client;
use saint_contracts::HealthResponse;
use saint_core::orchestration::OrchestrationSnapshot;
use saint_providers::ProviderRegistry;
use tokio::sync::Mutex;

const MAX_PROXY_BODY_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone)]
pub struct AppState {
    pub upstream_url: Option<String>,
    pub db_path: Option<PathBuf>,
    pub http_client: Client,
    pub orchestration: Arc<Mutex<OrchestrationSnapshot>>,
    pub providers: Arc<ProviderRegistry>,
}

impl AppState {
    pub fn new(upstream_url: Option<String>) -> Self {
        Self::with_db(upstream_url, None)
    }

    pub fn with_db(upstream_url: Option<String>, db_path: Option<PathBuf>) -> Self {
        let initial_snapshot = db_path
            .as_deref()
            .map(orchestration_routes::replay_snapshot_from_sqlite)
            .unwrap_or_default();
        Self {
            upstream_url: upstream_url.map(|u| u.trim_end_matches('/').to_string()),
            db_path,
            http_client: Client::new(),
            orchestration: Arc::new(Mutex::new(initial_snapshot)),
            providers: Arc::new(ProviderRegistry::with_defaults()),
        }
    }
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health_handler))
        .route("/ws", get(ws_proxy::ws_proxy_handler))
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
        .route("/api/rust/db/projects", get(db_routes::list_projects_handler))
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

    #[tokio::test]
    async fn proxies_websocket_messages_bidirectionally() {
        use axum::extract::WebSocketUpgrade;
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::{connect_async, tungstenite::Message as TungMessage};

        let upstream_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let upstream_addr = upstream_listener.local_addr().expect("addr");
        let upstream_app = Router::new().route(
            "/ws",
            get(|ws: WebSocketUpgrade| async move {
                ws.on_upgrade(|mut socket| async move {
                    while let Some(Ok(msg)) = socket.recv().await {
                        if let axum::extract::ws::Message::Text(text) = msg {
                            let _ = socket
                                .send(axum::extract::ws::Message::Text(
                                    format!("echo:{text}").into(),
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

        let (mut client, _) = connect_async(format!("ws://{proxy_addr}/ws"))
            .await
            .expect("connect ws");
        client
            .send(TungMessage::Text("hello-saint".into()))
            .await
            .expect("send");
        let reply = client.next().await.expect("reply").expect("ok");
        assert_eq!(reply, TungMessage::Text("echo:hello-saint".into()));

        proxy_server.abort();
        upstream_server.abort();
    }

    #[tokio::test]
    async fn workspace_endpoints_list_read_and_block_traversal() {
        let dir = std::env::temp_dir().join(format!(
            "saint-rust-ws-test-{}",
            std::process::id()
        ));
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

        // Missing effort -> rejected with 400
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

        // Valid effort -> accepted with 200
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
        let db_file = std::env::temp_dir().join(format!(
            "saint-rust-orch-{}.sqlite",
            std::process::id()
        ));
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

        // Verify a fresh AppState replays the persisted project from SQLite on startup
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
        registry.register(Arc::new(saint_providers::claude::ClaudeCliAdapter::with_args(
            "sh",
            vec!["-c".to_string(), script.to_string()],
        )));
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
}
