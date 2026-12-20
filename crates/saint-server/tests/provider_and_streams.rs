use std::{path::PathBuf, sync::Arc, time::Duration};

use axum::http::{HeaderMap, HeaderValue};
use saint_server::{
    AppState, auth, build_router, config::ServerConfig, rpc, rpc_ws::RpcOutcome,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

fn make_isolated_state(auth_token: Option<&str>, mode: &str) -> (AppState, PathBuf) {
    let base = std::env::temp_dir().join(format!("saint-streams-test-{}", Uuid::new_v4()));
    let state_dir = base.join("userdata");
    let mut cfg = ServerConfig::from_env_and_args();
    cfg.host = "127.0.0.1".to_string();
    cfg.port = 0;
    cfg.base_dir = base.clone();
    cfg.state_dir = state_dir.clone();
    cfg.db_path = state_dir.join("state.sqlite");
    cfg.settings_path = state_dir.join("settings.json");
    cfg.keybindings_path = state_dir.join("keybindings.json");
    cfg.attachments_dir = state_dir.join("attachments");
    cfg.worktrees_dir = base.join("worktrees");
    cfg.logs_dir = state_dir.join("logs");
    cfg.auth_token = auth_token.map(ToString::to_string);
    cfg.public_url = None;
    cfg.mode = mode.to_string();
    cfg.upstream_url = None;
    let state = AppState::from_config(cfg);
    (state, base)
}

async fn recv_chunk(rx: &mut mpsc::Receiver<String>) -> Value {
    let raw = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("chunk timeout")
        .expect("channel open");
    let frame: Value = serde_json::from_str(&raw).expect("valid chunk json");
    assert_eq!(frame["_tag"], "Chunk");
    frame["values"][0].clone()
}

#[tokio::test]
async fn server_subscriptions_emit_initial_snapshots_and_live_updates() {
    let (state, temp_dir) = make_isolated_state(None, "server");
    let state = Arc::new(state);

    // 1. server.subscribeProviderStatuses immediately emits `{ providers }` and live updates.
    let (prov_tx, mut prov_rx) = mpsc::channel(16);
    let prov_handle = match rpc::dispatch(
        state.clone(),
        "server.subscribeProviderStatuses".into(),
        json!({}),
        "sub-prov".into(),
        prov_tx,
    )
    .await
    {
        RpcOutcome::Stream(h) => h,
        RpcOutcome::Unary(_) => panic!("expected stream"),
    };
    let initial_prov = recv_chunk(&mut prov_rx).await;
    assert_eq!(
        initial_prov["providers"].as_array().map(Vec::len),
        Some(10),
        "initial provider statuses snapshot must emit immediately"
    );

    // 2. server.subscribeConfig immediately emits `{ type: "snapshot", config }`.
    let (cfg_tx, mut cfg_rx) = mpsc::channel(16);
    let cfg_handle = match rpc::dispatch(
        state.clone(),
        "server.subscribeConfig".into(),
        json!({}),
        "sub-cfg".into(),
        cfg_tx,
    )
    .await
    {
        RpcOutcome::Stream(h) => h,
        RpcOutcome::Unary(_) => panic!("expected stream"),
    };
    let initial_cfg = recv_chunk(&mut cfg_rx).await;
    assert_eq!(initial_cfg["type"], "snapshot");
    assert_eq!(
        initial_cfg["config"]["providers"].as_array().map(Vec::len),
        Some(10)
    );

    // 3. server.subscribeSettings immediately emits `{ settings }`.
    let (set_tx, mut set_rx) = mpsc::channel(16);
    let set_handle = match rpc::dispatch(
        state.clone(),
        "server.subscribeSettings".into(),
        json!({}),
        "sub-set".into(),
        set_tx,
    )
    .await
    {
        RpcOutcome::Stream(h) => h,
        RpcOutcome::Unary(_) => panic!("expected stream"),
    };
    let initial_set = recv_chunk(&mut set_rx).await;
    assert!(initial_set.get("settings").is_some());
    assert!(initial_set.get("type").is_none());

    // 4. server.subscribeKeepAwake immediately emits `{ keepAwake }`.
    let (ka_tx, mut ka_rx) = mpsc::channel(16);
    let ka_handle = match rpc::dispatch(
        state.clone(),
        "server.subscribeKeepAwake".into(),
        json!({}),
        "sub-ka".into(),
        ka_tx,
    )
    .await
    {
        RpcOutcome::Stream(h) => h,
        RpcOutcome::Unary(_) => panic!("expected stream"),
    };
    let initial_ka = recv_chunk(&mut ka_rx).await;
    assert_eq!(initial_ka["keepAwake"]["mode"], "off");
    assert!(initial_ka["keepAwake"]["available"].is_boolean());

    // 5. server.subscribeLifecycle emits both welcome and ready.
    let (life_tx, mut life_rx) = mpsc::channel(16);
    let life_handle = match rpc::dispatch(
        state.clone(),
        "server.subscribeLifecycle".into(),
        json!({}),
        "sub-life".into(),
        life_tx,
    )
    .await
    {
        RpcOutcome::Stream(h) => h,
        RpcOutcome::Unary(_) => panic!("expected stream"),
    };
    let life_1 = recv_chunk(&mut life_rx).await;
    let life_2 = recv_chunk(&mut life_rx).await;
    assert_eq!(life_1["type"], "welcome");
    assert_eq!(life_2["type"], "ready");

    // 6. Triggering server.refreshProviders broadcasts to providerStatuses + config streams.
    let (noop_tx, _noop_rx) = mpsc::channel(4);
    let refresh_outcome = rpc::dispatch(
        state.clone(),
        "server.refreshProviders".into(),
        json!({}),
        "req-refresh".into(),
        noop_tx.clone(),
    )
    .await;
    assert!(matches!(refresh_outcome, RpcOutcome::Unary(Ok(_))));
    let pushed_prov = recv_chunk(&mut prov_rx).await;
    assert_eq!(pushed_prov["providers"].as_array().map(Vec::len), Some(10));
    let pushed_cfg = recv_chunk(&mut cfg_rx).await;
    assert_eq!(pushed_cfg["type"], "providerStatuses");

    // 7. Updating provider settings broadcasts settings + updated provider statuses + keepAwake.
    let update_outcome = rpc::dispatch(
        state.clone(),
        "server.updateSettings".into(),
        json!({
            "keepAwakeMode": "agent",
            "providers": { "codex": { "enabled": false } }
        }),
        "req-update-settings".into(),
        noop_tx.clone(),
    )
    .await;
    assert!(matches!(update_outcome, RpcOutcome::Unary(Ok(_))));
    let updated_set = recv_chunk(&mut set_rx).await;
    assert_eq!(updated_set["settings"]["keepAwakeMode"], "agent");
    assert!(updated_set.get("type").is_none());
    let updated_prov = recv_chunk(&mut prov_rx).await;
    let codex = updated_prov["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["provider"] == "codex")
        .unwrap();
    assert_eq!(codex["enabled"], false);
    let updated_ka = recv_chunk(&mut ka_rx).await;
    assert_eq!(updated_ka["keepAwake"]["mode"], "agent");
    let repeated = rpc::dispatch(
        state.clone(),
        "server.updateSettings".into(),
        json!({"keepAwakeMode":"agent"}),
        "req-same-mode".into(),
        noop_tx.clone(),
    ).await;
    assert!(matches!(repeated, RpcOutcome::Unary(Ok(_))));
    assert!(tokio::time::timeout(std::time::Duration::from_millis(100), ka_rx.recv()).await.is_err());

    // 8. Runtime status & diagnostics satisfy contract fields.
    let rt = match rpc::dispatch(
        state.clone(),
        "server.getRuntimeStatus".into(),
        json!({}),
        "req-rt".into(),
        noop_tx.clone(),
    )
    .await
    {
        RpcOutcome::Unary(Ok(v)) => v,
        _ => panic!("expected runtime status"),
    };
    assert_eq!(rt["runtime"], "rust");
    assert!(rt.get("maxStallMs").is_some());
    assert!(rt.get("lastStall").is_some());

    let diag = match rpc::dispatch(
        state.clone(),
        "server.getDiagnostics".into(),
        json!({}),
        "req-diag".into(),
        noop_tx,
    )
    .await
    {
        RpcOutcome::Unary(Ok(v)) => v,
        _ => panic!("expected diagnostics"),
    };
    assert!(diag["generatedAt"].as_str().is_some());
    assert!(diag["process"]["memory"]["rssBytes"].as_u64().is_some());
    assert!(diag["projection"]["projectCount"].as_u64().is_some());

    prov_handle.abort();
    cfg_handle.abort();
    set_handle.abort();
    ka_handle.abort();
    life_handle.abort();
    let _ = std::fs::remove_dir_all(temp_dir);
}

#[tokio::test]
async fn desktop_auth_cors_and_origin_rules_work_end_to_end() {
    let token = "desktop-test-token-123";
    let (state, temp_dir) = make_isolated_state(Some(token), "desktop");

    // Trusted origin rules: allow tauri + loopback dev origins, reject evil external origins.
    let mut headers = HeaderMap::new();
    headers.insert("host", HeaderValue::from_static("127.0.0.1:3773"));
    assert!(auth::is_trusted_origin("tauri://localhost", &headers, &state.config));
    assert!(auth::is_trusted_origin("http://tauri.localhost", &headers, &state.config));
    assert!(auth::is_trusted_origin("http://127.0.0.1:5733", &headers, &state.config));
    assert!(auth::is_trusted_origin("http://localhost:5733", &headers, &state.config));
    assert!(!auth::is_trusted_origin("https://evil.example", &headers, &state.config));

    let app = build_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let base = format!("http://{addr}");
    let client = reqwest::Client::new();

    // 1. CORS header emitted for tauri://localhost on /ws/negotiate
    let neg_resp = client
        .get(format!("{base}/ws/negotiate?x-saint-protocol-epoch=1&x-saint-protocol-min-revision=3&x-saint-protocol-max-revision=3"))
        .header("origin", "tauri://localhost")
        .send()
        .await
        .unwrap();
    assert_eq!(neg_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        neg_resp
            .headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("tauri://localhost")
    );

    // 2. Bearer desktop auth token authenticates /api/auth/session & returns full descriptor
    let sess_resp = client
        .get(format!("{base}/api/auth/session"))
        .header("authorization", format!("Bearer {token}"))
        .header("origin", "tauri://localhost")
        .send()
        .await
        .unwrap();
    assert_eq!(sess_resp.status(), reqwest::StatusCode::OK);
    let sess_json: Value = sess_resp.json().await.unwrap();
    assert_eq!(sess_json["authenticated"], true);
    assert_eq!(sess_json["auth"]["policy"], "desktop-managed-local");
    assert_eq!(sess_json["auth"]["sessionCookieName"], "saint_session");

    // 3. /api/auth/bootstrap accepts desktop token and sets session cookie
    let boot_resp = client
        .post(format!("{base}/api/auth/bootstrap"))
        .header("origin", "tauri://localhost")
        .json(&json!({ "credential": token }))
        .send()
        .await
        .unwrap();
    assert_eq!(boot_resp.status(), reqwest::StatusCode::OK);
    assert!(boot_resp.headers().get("set-cookie").is_some());
    assert_eq!(
        boot_resp
            .headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("tauri://localhost")
    );

    // 4. /api/auth/bootstrap/bearer returns bearer sessionToken
    let bearer_resp = client
        .post(format!("{base}/api/auth/bootstrap/bearer"))
        .header("origin", "tauri://localhost")
        .json(&json!({ "credential": token }))
        .send()
        .await
        .unwrap();
    assert_eq!(bearer_resp.status(), reqwest::StatusCode::OK);
    let bearer_json: Value = bearer_resp.json().await.unwrap();
    assert_eq!(bearer_json["authenticated"], true);
    assert_eq!(bearer_json["sessionMethod"], "bearer-session-token");
    assert!(bearer_json["sessionToken"].as_str().is_some_and(|s| !s.is_empty()));

    server_task.abort();
    let _ = std::fs::remove_dir_all(temp_dir);
}
