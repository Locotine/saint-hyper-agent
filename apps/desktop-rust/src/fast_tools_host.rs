// FILE: fast_tools_host.rs
// Purpose: Authenticated loopback TCP bridge hosting Saint's native Rust Fast Tools
//          (`SAINT_RUST_TOOLS_PORT` / `SAINT_RUST_TOOLS_TOKEN`) inside `saint-desktop`.
//          Supports keep-alive multiplexed JSON-line requests with concurrent tokio
//          dispatch, constant-time token verification, message size limits, and timeouts.
// Layer: Native Fast Tools subsystem

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Semaphore};
use uuid::Uuid;

use crate::fast_tools::patch::{execute_patch_lines, FastToolsPatchLinesRequest};
use crate::fast_tools::paths::read_workspace_text_file;
use crate::fast_tools::read::{execute_read, FastToolsReadRequest};
use crate::fast_tools::replace::{execute_replace_in_files, FastToolsReplaceInFilesRequest};
use crate::fast_tools::repomap::{execute_repo_map, FastToolsRepoMapRequest};
use crate::fast_tools::search::{execute_search, FastToolsSearchRequest};
use crate::fast_tools::structured::{execute_patch_structured, FastToolsPatchStructuredRequest};
use crate::fast_tools::syntax::check_syntax_text;
use crate::fast_tools::write::{execute_write_file, FastToolsWriteFileRequest};
use crate::fast_tools::{
    FastToolsError, FastToolsErrorPayload, FAST_TOOLS_MAX_MESSAGE_BYTES,
    FAST_TOOLS_PROTOCOL_VERSION,
};

const MAX_HANDSHAKE_LINE_BYTES: usize = 64 * 1024;
const MAX_CONCURRENT_OPS: usize = 16;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HelloMessage {
    #[serde(rename = "type")]
    msg_type: String,
    token: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReadyMessage {
    #[serde(rename = "type")]
    msg_type: &'static str,
    version: u32,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct HandshakeErrorMessage {
    #[serde(rename = "type")]
    msg_type: &'static str,
    code: &'static str,
    message: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BridgeRequestEnvelope {
    id: String,
    op: String,
    params: JsonValue,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct BridgeResponseEnvelope {
    id: String,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<JsonValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<FastToolsErrorPayload>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyntaxCheckRequest {
    cwd: String,
    path: String,
}

/// Constant-time byte comparison for bridge bearer tokens.
pub fn constant_time_token_eq(expected: &[u8], provided: &[u8]) -> bool {
    let mut diff = expected.len() ^ provided.len();
    let max_len = expected.len().max(provided.len());
    for i in 0..max_len {
        let a = expected.get(i).copied().unwrap_or(0);
        let b = provided.get(i).copied().unwrap_or(0);
        diff |= usize::from(a ^ b);
    }
    diff == 0
}

fn dispatch_sync_op(op: &str, params: JsonValue) -> Result<JsonValue, FastToolsError> {
    match op {
        "read" => {
            let req: FastToolsReadRequest = serde_json::from_value(params).map_err(|err| {
                FastToolsError::new("invalid_input", format!("Invalid read params: {err}"))
            })?;
            let res = execute_read(&req)?;
            serde_json::to_value(res)
                .map_err(|err| FastToolsError::new("internal", format!("Serialize error: {err}")))
        }
        "search" => {
            let req: FastToolsSearchRequest = serde_json::from_value(params).map_err(|err| {
                FastToolsError::new("invalid_input", format!("Invalid search params: {err}"))
            })?;
            let res = execute_search(&req)?;
            serde_json::to_value(res)
                .map_err(|err| FastToolsError::new("internal", format!("Serialize error: {err}")))
        }
        "patchLines" => {
            let req: FastToolsPatchLinesRequest =
                serde_json::from_value(params).map_err(|err| {
                    FastToolsError::new(
                        "invalid_input",
                        format!("Invalid patchLines params: {err}"),
                    )
                })?;
            let res = execute_patch_lines(&req)?;
            serde_json::to_value(res)
                .map_err(|err| FastToolsError::new("internal", format!("Serialize error: {err}")))
        }
        "replaceInFiles" => {
            let req: FastToolsReplaceInFilesRequest =
                serde_json::from_value(params).map_err(|err| {
                    FastToolsError::new(
                        "invalid_input",
                        format!("Invalid replaceInFiles params: {err}"),
                    )
                })?;
            let res = execute_replace_in_files(&req)?;
            serde_json::to_value(res)
                .map_err(|err| FastToolsError::new("internal", format!("Serialize error: {err}")))
        }
        "patchStructured" => {
            let req: FastToolsPatchStructuredRequest =
                serde_json::from_value(params).map_err(|err| {
                    FastToolsError::new(
                        "invalid_input",
                        format!("Invalid patchStructured params: {err}"),
                    )
                })?;
            let res = execute_patch_structured(&req)?;
            serde_json::to_value(res)
                .map_err(|err| FastToolsError::new("internal", format!("Serialize error: {err}")))
        }
        "syntaxCheck" => {
            let req: SyntaxCheckRequest = serde_json::from_value(params).map_err(|err| {
                FastToolsError::new("invalid_input", format!("Invalid syntaxCheck params: {err}"))
            })?;
            let loaded = read_workspace_text_file(&req.cwd, &req.path)?;
            let res = check_syntax_text(&loaded.file.relative_path, &loaded.text);
            serde_json::to_value(res)
                .map_err(|err| FastToolsError::new("internal", format!("Serialize error: {err}")))
        }
        "repoMap" => {
            let req: FastToolsRepoMapRequest = serde_json::from_value(params).map_err(|err| {
                FastToolsError::new("invalid_input", format!("Invalid repoMap params: {err}"))
            })?;
            let res = execute_repo_map(&req)?;
            serde_json::to_value(res)
                .map_err(|err| FastToolsError::new("internal", format!("Serialize error: {err}")))
        }
        "writeFile" => {
            let req: FastToolsWriteFileRequest = serde_json::from_value(params).map_err(|err| {
                FastToolsError::new("invalid_input", format!("Invalid writeFile params: {err}"))
            })?;
            let res = execute_write_file(&req)?;
            serde_json::to_value(res)
                .map_err(|err| FastToolsError::new("internal", format!("Serialize error: {err}")))
        }
        other => Err(FastToolsError::new(
            "invalid_input",
            format!("Unsupported fast tools op \"{other}\"."),
        )),
    }
}

async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<Option<Vec<u8>>> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            return Ok(Some(buf));
        }
        if let Some(pos) = memchr::memchr(b'\n', available) {
            if buf.len() + pos > max_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "Message line exceeded size limit",
                ));
            }
            buf.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            return Ok(Some(buf));
        }
        if buf.len() + available.len() > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Message line exceeded size limit",
            ));
        }
        buf.extend_from_slice(available);
        let consumed = available.len();
        reader.consume(consumed);
    }
}

async fn handle_client_connection(
    stream: TcpStream,
    expected_token: Arc<String>,
    semaphore: Arc<Semaphore>,
    shutdown: Arc<AtomicBool>,
) {
    let _ = stream.set_nodelay(true);
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    let handshake_res = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        read_bounded_line(&mut reader, MAX_HANDSHAKE_LINE_BYTES),
    )
    .await;

    let first_line = match handshake_res {
        Ok(Ok(Some(bytes))) => bytes,
        _ => return,
    };

    let hello: HelloMessage = match serde_json::from_slice::<HelloMessage>(&first_line) {
        Ok(msg) if msg.msg_type == "hello" => msg,
        _ => {
            let err = HandshakeErrorMessage {
                msg_type: "error",
                code: "unauthorized",
                message: "Expected hello handshake.".to_string(),
            };
            if let Ok(mut payload) = serde_json::to_vec(&err) {
                payload.push(b'\n');
                let _ = write_half.write_all(&payload).await;
            }
            return;
        }
    };

    if !constant_time_token_eq(expected_token.as_bytes(), hello.token.as_bytes()) {
        let err = HandshakeErrorMessage {
            msg_type: "error",
            code: "unauthorized",
            message: "Invalid fast tools bridge token.".to_string(),
        };
        if let Ok(mut payload) = serde_json::to_vec(&err) {
            payload.push(b'\n');
            let _ = write_half.write_all(&payload).await;
        }
        return;
    }

    let ready = ReadyMessage {
        msg_type: "ready",
        version: FAST_TOOLS_PROTOCOL_VERSION,
    };
    if let Ok(mut payload) = serde_json::to_vec(&ready) {
        payload.push(b'\n');
        if write_half.write_all(&payload).await.is_err() {
            return;
        }
    }

    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(64);
    let writer_task = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if write_half.write_all(&frame).await.is_err() {
                break;
            }
        }
    });

    while !shutdown.load(Ordering::Relaxed) {
        let line = match read_bounded_line(&mut reader, FAST_TOOLS_MAX_MESSAGE_BYTES).await {
            Ok(Some(bytes)) => bytes,
            Ok(None) => break,
            Err(_) => break,
        };
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        let req: BridgeRequestEnvelope = match serde_json::from_slice(&line) {
            Ok(parsed) => parsed,
            Err(err) => {
                let envelope = BridgeResponseEnvelope {
                    id: String::new(),
                    ok: false,
                    result: None,
                    error: Some(FastToolsErrorPayload {
                        code: "invalid_input".to_string(),
                        message: format!("Malformed request JSON: {err}"),
                    }),
                };
                if let Ok(mut payload) = serde_json::to_vec(&envelope) {
                    payload.push(b'\n');
                    let _ = tx.send(payload).await;
                }
                continue;
            }
        };

        let tx_clone = tx.clone();
        let sem_clone = Arc::clone(&semaphore);
        tokio::spawn(async move {
            let Ok(_permit) = sem_clone.acquire_owned().await else {
                return;
            };
            let req_id = req.id;
            let op = req.op;
            let params = req.params;
            let outcome = tokio::time::timeout(
                REQUEST_TIMEOUT,
                tokio::task::spawn_blocking(move || dispatch_sync_op(&op, params)),
            )
            .await;

            let envelope = match outcome {
                Ok(Ok(Ok(value))) => BridgeResponseEnvelope {
                    id: req_id,
                    ok: true,
                    result: Some(value),
                    error: None,
                },
                Ok(Ok(Err(err))) => BridgeResponseEnvelope {
                    id: req_id,
                    ok: false,
                    result: None,
                    error: Some(FastToolsErrorPayload {
                        code: err.code.to_string(),
                        message: err.message,
                    }),
                },
                Ok(Err(join_err)) => BridgeResponseEnvelope {
                    id: req_id,
                    ok: false,
                    result: None,
                    error: Some(FastToolsErrorPayload {
                        code: "internal".to_string(),
                        message: format!("Fast tools worker failed: {join_err}"),
                    }),
                },
                Err(_) => BridgeResponseEnvelope {
                    id: req_id,
                    ok: false,
                    result: None,
                    error: Some(FastToolsErrorPayload {
                        code: "internal".to_string(),
                        message: "Fast tools request timed out.".to_string(),
                    }),
                },
            };

            if let Ok(mut payload) = serde_json::to_vec(&envelope) {
                if payload.len() <= FAST_TOOLS_MAX_MESSAGE_BYTES {
                    payload.push(b'\n');
                    let _ = tx_clone.send(payload).await;
                } else {
                    let overflow = BridgeResponseEnvelope {
                        id: envelope.id,
                        ok: false,
                        result: None,
                        error: Some(FastToolsErrorPayload {
                            code: "internal".to_string(),
                            message: "Response exceeded bridge message size limit.".to_string(),
                        }),
                    };
                    if let Ok(mut err_payload) = serde_json::to_vec(&overflow) {
                        err_payload.push(b'\n');
                        let _ = tx_clone.send(err_payload).await;
                    }
                }
            }
        });
    }

    drop(tx);
    let _ = writer_task.await;
}

pub struct FastToolsHostManager {
    bridge_port: u16,
    bridge_token: String,
    shutdown: Arc<AtomicBool>,
}

impl FastToolsHostManager {
    pub fn start() -> Self {
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let shutdown = Arc::new(AtomicBool::new(false));

        let std_listener = std::net::TcpListener::bind("127.0.0.1:0");
        let Ok(std_listener) = std_listener else {
            return Self {
                bridge_port: 0,
                bridge_token: token,
                shutdown,
            };
        };
        let port = std_listener
            .local_addr()
            .map(|addr| addr.port())
            .unwrap_or(0);
        if port == 0 || std_listener.set_nonblocking(true).is_err() {
            return Self {
                bridge_port: 0,
                bridge_token: token,
                shutdown,
            };
        }

        let token_arc = Arc::new(token.clone());
        let shutdown_clone = Arc::clone(&shutdown);
        let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_OPS));

        std::thread::Builder::new()
            .name("saint-fast-tools-host".to_string())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                else {
                    return;
                };
                rt.block_on(async move {
                    let Ok(listener) = TcpListener::from_std(std_listener) else {
                        return;
                    };
                    loop {
                        if shutdown_clone.load(Ordering::Relaxed) {
                            break;
                        }
                        match tokio::time::timeout(Duration::from_millis(250), listener.accept()).await {
                            Ok(Ok((stream, _addr))) => {
                                let tok = Arc::clone(&token_arc);
                                let sem = Arc::clone(&semaphore);
                                let sd = Arc::clone(&shutdown_clone);
                                tokio::spawn(handle_client_connection(stream, tok, sem, sd));
                            }
                            Ok(Err(_)) => break,
                            Err(_) => continue,
                        }
                    }
                });
            })
            .ok();

        Self {
            bridge_port: port,
            bridge_token: token,
            shutdown,
        }
    }

    pub fn bridge_port(&self) -> u16 {
        self.bridge_port
    }

    pub fn bridge_token(&self) -> &str {
        &self.bridge_token
    }

    pub fn stop_sync(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        // Poke listener on loopback so accept returns promptly if needed.
        if self.bridge_port > 0 {
            let _ = std::net::TcpStream::connect_timeout(
                &std::net::SocketAddr::from(([127, 0, 0, 1], self.bridge_port)),
                Duration::from_millis(50),
            );
        }
    }
}

impl Drop for FastToolsHostManager {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fast_tools::hashline::{compute_file_etag, compute_line_hash, format_anchor};
    use std::io::{BufRead, Write};

    fn make_temp_workspace(prefix: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn constant_time_token_comparison_checks_exact_equality() {
        assert!(constant_time_token_eq(b"secret123", b"secret123"));
        assert!(!constant_time_token_eq(b"secret123", b"secret124"));
        assert!(!constant_time_token_eq(b"secret123", b"secret12"));
        assert!(!constant_time_token_eq(b"secret123", b""));
    }

    #[test]
    fn hashline_is_whitespace_invariant_and_deterministic() {
        let h1 = compute_line_hash("const x = 1;");
        let h2 = compute_line_hash("const x = 1;   \t\r");
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 2);
        assert_eq!(compute_file_etag(b"hello\n").len(), 16);
    }

    #[test]
    fn blocks_path_traversal_and_dot_git_access() {
        let ws = make_temp_workspace("saint-ft-sec");
        let err1 = execute_read(&FastToolsReadRequest {
            cwd: ws.to_string_lossy().to_string(),
            path: "../outside.txt".to_string(),
            mode: "lines".to_string(),
            start: None,
            end: None,
            symbol: None,
            if_none_match: None,
        })
        .unwrap_err();
        assert_eq!(err1.code, "escapes_workspace");

        let err2 = execute_read(&FastToolsReadRequest {
            cwd: ws.to_string_lossy().to_string(),
            path: ".git/config".to_string(),
            mode: "lines".to_string(),
            start: None,
            end: None,
            symbol: None,
            if_none_match: None,
        })
        .unwrap_err();
        assert_eq!(err2.code, "escapes_workspace");
        let _ = std::fs::remove_dir_all(ws);
    }

    #[test]
    fn read_outline_patch_and_syntax_check_end_to_end() {
        let ws = make_temp_workspace("saint-ft-e2e");
        let file = ws.join("sample.ts");
        let content = "\u{FEFF}import { a } from \"./a\";\r\nexport function add(x: number, y: number) {\r\n  return x + y;\r\n}\r\n";
        std::fs::write(&file, content).unwrap();

        let outline = execute_read(&FastToolsReadRequest {
            cwd: ws.to_string_lossy().to_string(),
            path: "sample.ts".to_string(),
            mode: "outline".to_string(),
            start: None,
            end: None,
            symbol: None,
            if_none_match: None,
        })
        .unwrap();
        let (etag, anchor_line3) = match outline {
            crate::fast_tools::read::FastToolsReadResponse::Outline {
                etag,
                imports,
                symbols,
                ..
            } => {
                assert_eq!(imports.len(), 1);
                assert_eq!(symbols.len(), 1);
                assert_eq!(symbols[0].name, "add");
                (etag, format_anchor(3, "  return x + y;"))
            }
            _ => panic!("Expected outline response"),
        };

        // ifNoneMatch short-circuit
        let unchanged = execute_read(&FastToolsReadRequest {
            cwd: ws.to_string_lossy().to_string(),
            path: "sample.ts".to_string(),
            mode: "lines".to_string(),
            start: None,
            end: None,
            symbol: None,
            if_none_match: Some(etag.clone()),
        })
        .unwrap();
        assert!(matches!(
            unchanged,
            crate::fast_tools::read::FastToolsReadResponse::Unchanged { unchanged: true, .. }
        ));

        // Patch line 3 preserving BOM & CRLF
        let patched = execute_patch_lines(&FastToolsPatchLinesRequest {
            cwd: ws.to_string_lossy().to_string(),
            path: "sample.ts".to_string(),
            etag: Some(etag),
            edits: vec![crate::fast_tools::patch::FastToolsLineEditInput {
                start: Some(anchor_line3),
                end: None,
                old: None,
                after: None,
                before: None,
                content: "  return x * y;".to_string(),
            }],
        })
        .unwrap();
        match patched {
            crate::fast_tools::patch::FastToolsPatchLinesResponse::Applied { ok, syntax, .. } => {
                assert!(ok);
                assert!(syntax.checked);
                assert!(syntax.ok);
            }
            _ => panic!("Expected applied response"),
        }

        let updated = std::fs::read_to_string(&file).unwrap();
        assert!(updated.starts_with('\u{FEFF}'));
        assert!(updated.contains("return x * y;\r\n"));

        let _ = std::fs::remove_dir_all(ws);
    }

    #[test]
    fn structured_jsonc_and_toml_preserve_comments() {
        let ws = make_temp_workspace("saint-ft-struct");
        let jsonc = ws.join("tsconfig.json");
        std::fs::write(
            &jsonc,
            "{\n  // keep comment\n  \"compilerOptions\": {\n    \"strict\": false\n  }\n}\n",
        )
        .unwrap();
        let res = execute_patch_structured(&FastToolsPatchStructuredRequest {
            cwd: ws.to_string_lossy().to_string(),
            path: "tsconfig.json".to_string(),
            etag: None,
            format: None,
            ops: vec![crate::fast_tools::structured::FastToolsStructuredOpInput {
                op: "set".to_string(),
                pointer: "/compilerOptions/strict".to_string(),
                value: Some(JsonValue::Bool(true)),
            }],
        })
        .unwrap();
        assert!(matches!(
            res,
            crate::fast_tools::structured::FastToolsPatchStructuredResponse::Applied { ok: true, .. }
        ));
        let jsonc_after = std::fs::read_to_string(&jsonc).unwrap();
        assert!(jsonc_after.contains("// keep comment"));
        assert!(jsonc_after.contains("\"strict\": true"));

        let toml_file = ws.join("Cargo.toml");
        std::fs::write(
            &toml_file,
            "# header comment\n[package]\nname = \"demo\"\nversion = \"0.1.0\" # inline\n",
        )
        .unwrap();
        let res2 = execute_patch_structured(&FastToolsPatchStructuredRequest {
            cwd: ws.to_string_lossy().to_string(),
            path: "Cargo.toml".to_string(),
            etag: None,
            format: None,
            ops: vec![crate::fast_tools::structured::FastToolsStructuredOpInput {
                op: "set".to_string(),
                pointer: "/package/version".to_string(),
                value: Some(JsonValue::String("0.2.0".to_string())),
            }],
        })
        .unwrap();
        assert!(matches!(
            res2,
            crate::fast_tools::structured::FastToolsPatchStructuredResponse::Applied { ok: true, .. }
        ));
        let toml_after = std::fs::read_to_string(&toml_file).unwrap();
        assert!(toml_after.contains("# header comment"));
        assert!(toml_after.contains("version = \"0.2.0\" # inline"));

        let _ = std::fs::remove_dir_all(ws);
    }

    #[test]
    fn loopback_bridge_authenticates_and_serves_multiplexed_requests() {
        let host = FastToolsHostManager::start();
        assert!(host.bridge_port() > 0);
        let ws = make_temp_workspace("saint-ft-bridge");
        std::fs::write(ws.join("hello.txt"), "alpha\nbeta\ngamma\n").unwrap();

        // Wrong token must be rejected.
        {
            let mut bad = std::net::TcpStream::connect(("127.0.0.1", host.bridge_port())).unwrap();
            writeln!(bad, "{{\"type\":\"hello\",\"token\":\"wrong\"}}").unwrap();
            let mut reader = std::io::BufReader::new(bad);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.contains("unauthorized"));
        }

        // Valid token serves concurrent requests over one persistent socket.
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", host.bridge_port())).unwrap();
        writeln!(
            stream,
            "{}",
            serde_json::json!({ "type": "hello", "token": host.bridge_token() })
        )
        .unwrap();
        let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
        let mut ack = String::new();
        reader.read_line(&mut ack).unwrap();
        assert!(ack.contains("\"ready\""));

        let cwd = ws.to_string_lossy().to_string();
        writeln!(
            stream,
            "{}",
            serde_json::json!({
                "id": "req-1",
                "op": "read",
                "params": { "cwd": cwd, "path": "hello.txt", "mode": "lines" }
            })
        )
        .unwrap();
        writeln!(
            stream,
            "{}",
            serde_json::json!({
                "id": "req-2",
                "op": "search",
                "params": { "cwd": cwd, "query": "beta" }
            })
        )
        .unwrap();

        let mut resp1 = String::new();
        let mut resp2 = String::new();
        reader.read_line(&mut resp1).unwrap();
        reader.read_line(&mut resp2).unwrap();
        let responses = format!("{resp1}\n{resp2}");
        assert!(responses.contains("\"req-1\""));
        assert!(responses.contains("\"req-2\""));
        assert!(responses.contains("beta"));

        host.stop_sync();
        let _ = std::fs::remove_dir_all(ws);
    }
}
