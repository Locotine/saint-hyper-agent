//! An external client over the whole path: the stdio bridge, the loopback server it finds, the
//! integration's tools and what is left in the database.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use super::automation_tools::db_read;
use super::create_threads::tests::{agy, project, repo};
use super::target::tests::seed_statuses;
use crate::external_mcp_bridge::{
    consume_pairing_code, hash_external_mcp_secret, serve_stdio, Forwarder, CREDENTIAL_PREFIX,
    PAIRING_PREFIX,
};
use crate::external_mcp_runtime;
use crate::AppState;

const LATER: &str = "2099-01-01T00:00:00.000Z";

struct Client {
    state: Arc<AppState>,
    config: crate::config::ServerConfig,
    credential: String,
}

/// Pairs an integration named `id` for project `p-1`.
fn pair(state: &AppState, id: &str, capabilities: &[&str], per_minute: i64) -> String {
    let capabilities: Vec<String> = capabilities.iter().map(ToString::to_string).collect();
    let code = format!("{PAIRING_PREFIX}{id}");
    let credential = format!("{CREDENTIAL_PREFIX}{id}");
    let db = state.db.as_ref().unwrap().lock().unwrap();
    db.create_external_mcp_integration(
        id,
        "Editor",
        "other",
        &capabilities,
        "selected",
        &["p-1".to_string()],
        LATER,
        &hash_external_mcp_secret(&code),
        LATER,
        per_minute,
        1,
    )
    .unwrap();
    consume_pairing_code(&db, &code, &credential)
        .unwrap()
        .unwrap();
    credential
}

async fn serve(state: &Arc<AppState>, credential: String, dir: &std::path::Path) -> Client {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = (*state.config).clone();
    config.host = "127.0.0.1".into();
    config.public_url = None;
    config.port = listener.local_addr().unwrap().port();
    // The runtime file sits beside the database; each test has its own.
    config.db_path = dir.join("state.sqlite");
    let mut served = (**state).clone();
    served.config = Arc::new(config.clone());
    let state = Arc::new(served.clone());
    tokio::spawn(async move { axum::serve(listener, crate::build_router(served)).await });
    external_mcp_runtime::persist(&config).unwrap();
    Client {
        state,
        config,
        credential,
    }
}

impl Client {
    async fn lines(&self, input: String) -> Vec<Value> {
        let mut forwarder =
            Forwarder::new(self.config.db_path.clone(), self.credential.clone()).unwrap();
        forwarder.reconnect = Duration::ZERO;
        let (out, mut read) = tokio::io::duplex(4 * 1024 * 1024);
        serve_stdio(Arc::new(forwarder), input.as_bytes(), out)
            .await
            .unwrap();
        let mut text = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut read, &mut text)
            .await
            .unwrap();
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    async fn request(&self, method: &str, params: Value) -> Value {
        let line = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        self.lines(format!("{line}\n")).await.remove(0)
    }

    async fn tool(&self, name: &str, arguments: Value) -> Result<Value, Value> {
        let params = json!({ "name": name, "arguments": arguments });
        let answer = self.request("tools/call", params).await;
        let result = &answer["result"];
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{answer}"));
        let value = serde_json::from_str(text).unwrap_or_else(|_| json!(text));
        if result["isError"] == true {
            Err(value)
        } else {
            Ok(value)
        }
    }
}

fn code(result: Result<Value, Value>) -> String {
    result.unwrap_err()["error"]["code"]
        .as_str()
        .unwrap()
        .to_string()
}

fn setup() -> (Arc<AppState>, PathBuf) {
    let (state, tmp) = crate::rpc::features::tests::test_state();
    let root = tmp.join("repo");
    repo(&root);
    project(&state, "p-1", &root, "[]");
    project(&state, "p-2", &root, "[]");
    seed_statuses(&state);
    (state, tmp)
}

fn task(request_id: &str, prompt: &str) -> Value {
    let mut args = agy();
    args["requestId"] = json!(request_id);
    args["projectId"] = json!("p-1");
    args["prompt"] = json!(prompt);
    args
}

#[tokio::test]
async fn an_integration_creates_follows_and_messages_its_task() {
    let (state, tmp) = setup();
    let scopes = [
        "projects:read",
        "tasks:create",
        "tasks:read",
        "tasks:wait",
        "tasks:message",
        "computer:control",
    ];
    let credential = pair(&state, "i-work", &scopes, 100);
    let client = serve(&state, credential, &tmp).await;

    let listed = client.request("tools/list", json!({})).await;
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "saint_overview",
            "saint_capabilities",
            "saint_list_allowed_projects",
            "saint_create_task",
            "saint_wait_for_task",
            "saint_read_task",
            "saint_send_message",
            "saint_api_search",
            "saint_api_execute",
        ]
    );
    assert!(listed["result"]["tools"][0]
        .get("requiredCapability")
        .is_none());

    let overview = client.tool("saint_overview", json!({})).await.unwrap();
    assert_eq!(overview["projects"].as_array().unwrap().len(), 1);
    assert!(overview["projects"][0].get("recentThreads").is_none());
    assert_eq!(overview["providers"].as_array().unwrap().len(), 4);
    assert_eq!(overview["limits"]["concurrentAgentTasks"], 1);

    let mut docs = task("r-1", "Write the docs");
    docs["enableComputerControl"] = json!(true);
    let created = client
        .tool("saint_create_task", docs.clone())
        .await
        .unwrap();
    let thread_id = created["threadIds"][0].as_str().unwrap().to_string();
    let shell = db_read(&state, |db| db.get_thread_shell_json(&thread_id))
        .unwrap()
        .unwrap();
    assert_eq!(shell["creationSource"], "external_mcp");
    assert_eq!(shell["sourceThreadId"], Value::Null);
    assert_eq!(shell["envMode"], "worktree");
    assert_eq!(shell["runtimeMode"], "approval-required");
    let started: String = {
        let db = state.db.as_ref().unwrap().lock().unwrap();
        let sql = "SELECT payload_json FROM orchestration_events
                   WHERE event_type = 'thread.turn-start-requested' AND stream_id = ?1";
        let row = |r: &rusqlite::Row| r.get(0);
        db.connection().query_row(sql, [&thread_id], row).unwrap()
    };
    let started: Value = serde_json::from_str(&started).unwrap();
    assert_eq!(started["computerControlMode"], "request");
    let again = client.tool("saint_create_task", docs).await.unwrap();
    assert_eq!(again, created);
    let other = client
        .tool("saint_create_task", task("r-1", "Something else"))
        .await;
    assert_eq!(code(other), "idempotency_conflict");

    let read = client
        .tool("saint_read_task", json!({ "threadId": thread_id }))
        .await
        .unwrap();
    assert!(read["messages"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Write the docs"));
    let waited = client
        .tool(
            "saint_wait_for_task",
            json!({ "threadId": thread_id, "timeoutMs": 0 }),
        )
        .await
        .unwrap();
    assert_eq!(waited["threadId"], thread_id.as_str());
    assert_eq!(waited["terminal"] == true, waited["timedOut"] == false);

    let message = json!({ "threadId": thread_id, "message": "And tests", "requestId": "m-1" });
    let sent = client
        .tool("saint_send_message", message.clone())
        .await
        .unwrap();
    let resent = client.tool("saint_send_message", message).await.unwrap();
    assert_eq!(sent, resent);
    let messages = db_read(&state, |db| db.list_thread_messages_json(&thread_id)).unwrap();
    let copies = messages.iter().filter(|m| m["text"] == "And tests").count();
    assert_eq!(copies, 1);

    // A snippet has the same tools and nothing else.
    let snippet = json!({ "code": "const p = await api.saint.threads.listAllowedProjects({}); return { n: p.projects.length, other: typeof api.saint.hub }" });
    let ran = client.tool("saint_api_execute", snippet).await.unwrap();
    assert_eq!(ran["result"]["n"], 1, "{ran}");

    let rows: Vec<(String, String, String)> = {
        let db = client.state.db.as_ref().unwrap().lock().unwrap();
        let mut stmt = db
            .connection()
            .prepare(
                "SELECT tool, outcome, created_task_ids_json FROM external_mcp_audit_log
                 WHERE integration_id = 'i-work' AND tool = 'saint_create_task' ORDER BY rowid",
            )
            .unwrap();
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)));
        rows.unwrap().map(Result::unwrap).collect()
    };
    let outcomes: Vec<&str> = rows.iter().map(|row| row.1.as_str()).collect();
    assert_eq!(outcomes, ["success", "success", "error"]);
    assert_eq!(rows[0].2, json!([thread_id]).to_string());
}

#[tokio::test]
async fn scopes_projects_limits_and_revocation_hold() {
    let (state, tmp) = setup();
    let credential = pair(&state, "i-small", &["projects:read", "tasks:create"], 7);
    let client = serve(&state, credential, &tmp).await;

    let mut elsewhere = task("r-1", "x");
    elsewhere["projectId"] = json!("p-2");
    let denied = client.tool("saint_create_task", elsewhere).await;
    assert_eq!(code(denied), "project_denied");
    let mut local = task("r-1", "x");
    local["environment"] = json!("local");
    let denied = client.tool("saint_create_task", local).await;
    assert_eq!(code(denied), "capability_denied");
    let mut computer = task("r-1", "x");
    computer["enableComputerControl"] = json!(true);
    let denied = client.tool("saint_create_task", computer).await;
    assert_eq!(code(denied), "capability_denied");
    let mut full = task("r-1", "x");
    full["runtimeMode"] = json!("full-access");
    let denied = client.tool("saint_create_task", full).await;
    assert_eq!(code(denied), "capability_denied");
    let mut auto = task("r-1", "x");
    auto["runtimeMode"] = json!("auto");
    let refused = client.tool("saint_create_task", auto).await;
    assert!(refused.is_err());
    let read = client
        .tool("saint_read_task", json!({ "threadId": "any" }))
        .await;
    assert_eq!(code(read), "capability_denied");
    // A project tool answers in a batch, a notification does not, and one bad entry spoils
    // only itself.
    let batch = json!([
        { "jsonrpc": "2.0", "id": "a", "method": "ping" },
        { "jsonrpc": "2.0", "method": "notifications/initialized" },
        { "jsonrpc": "2.0", "id": "b", "method": "nope" },
        7,
    ]);
    let answers = client.lines(format!("{batch}\nnot json\n[]\n")).await;
    let answers_batch = answers.iter().find(|a| a.is_array()).unwrap();
    assert_eq!(answers_batch.as_array().unwrap().len(), 3);
    assert_eq!(answers_batch[0]["result"], json!({}));
    assert_eq!(answers_batch[1]["error"]["code"], -32601);
    assert_eq!(answers_batch[2]["error"]["code"], -32600);
    assert!(answers.iter().any(|a| a["error"]["code"] == -32700));

    client
        .tool("saint_list_allowed_projects", json!({}))
        .await
        .unwrap();
    let limited = client.tool("saint_list_allowed_projects", json!({})).await;
    let limited = limited.unwrap_err();
    assert_eq!(limited["error"]["code"], "rate_limited", "{limited}");
    assert_eq!(limited["error"]["details"]["retryAfterMs"], 1_000);

    let db = state.db.as_ref().unwrap();
    db.lock()
        .unwrap()
        .revoke_external_mcp_integration("i-small")
        .unwrap();
    let refused = client.request("ping", json!({})).await;
    assert_eq!(refused["error"]["code"], -32001);

    // Another process on the port cannot prove it is Saint, so the credential stays here.
    let path = external_mcp_runtime::runtime_state_path(&client.config.db_path);
    let raw = std::fs::read_to_string(&path).unwrap();
    let mut forged: Value = serde_json::from_str(&raw).unwrap();
    forged["externalMcpRuntimeSecret"] = json!("y".repeat(43));
    std::fs::write(&path, forged.to_string()).unwrap();
    let refused = client.request("ping", json!({})).await;
    assert!(refused["error"]["message"]
        .as_str()
        .unwrap()
        .contains("did not prove"));
}
