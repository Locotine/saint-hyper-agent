//! Native `editor.intelligence` service backed by an embedded persistent
//! TypeScript Language Service worker (`editor_ts_worker.mjs`).

use std::{
    process::Stdio,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Mutex,
};

use crate::rpc_ws::RpcError;

const TS_WORKER_SOURCE: &str = include_str!("editor_ts_worker.mjs");

struct WorkerProcess {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    _script_path: std::path::PathBuf,
}

#[derive(Clone, Default)]
pub struct EditorIntelligenceRuntime {
    worker: Arc<Mutex<Option<WorkerProcess>>>,
    next_id: Arc<AtomicU64>,
}

impl EditorIntelligenceRuntime {
    pub fn new() -> Self {
        Self::default()
    }

    async fn ensure_worker(
        slot: &mut Option<WorkerProcess>,
    ) -> Result<&mut WorkerProcess, RpcError> {
        if slot.is_none() {
            let script_path =
                std::env::temp_dir().join(format!("saint-ts-worker-{}.mjs", std::process::id()));
            tokio::fs::write(&script_path, TS_WORKER_SOURCE)
                .await
                .map_err(|e| RpcError::new(format!("Failed to stage TS worker: {e}")))?;

            let mut cmd = Command::new("node");
            #[cfg(windows)]
            cmd.creation_flags(0x0800_0000);
            cmd.arg(&script_path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            if let Ok(cwd) = std::env::current_dir() {
                cmd.env("SAINT_EDITOR_SEARCH_ROOT", cwd);
            }
            cmd.env("SAINT_EDITOR_MANIFEST_DIR", env!("CARGO_MANIFEST_DIR"));
            #[cfg(windows)]
            cmd.creation_flags(0x0800_0000);

            let mut child = cmd.spawn().map_err(|e| {
                RpcError::new(format!("Failed to start TypeScript language worker: {e}"))
            })?;
            let stdin = child
                .stdin
                .take()
                .ok_or_else(|| RpcError::new("Missing worker stdin"))?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| RpcError::new("Missing worker stdout"))?;

            *slot = Some(WorkerProcess {
                _child: child,
                stdin,
                stdout: BufReader::new(stdout),
                _script_path: script_path,
            });
        }
        Ok(slot.as_mut().unwrap())
    }

    pub async fn request(&self, payload: Value) -> Result<Value, RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let line = format!("{}\n", json!({ "id": id, "payload": payload }));

        let mut guard = self.worker.lock().await;
        for attempt in 0..2 {
            let worker = Self::ensure_worker(&mut guard).await?;
            if worker.stdin.write_all(line.as_bytes()).await.is_err()
                || worker.stdin.flush().await.is_err()
            {
                *guard = None;
                if attempt == 0 {
                    continue;
                }
                return Err(RpcError::new("Editor language worker write failed."));
            }

            let mut resp_line = String::new();
            match tokio::time::timeout(
                std::time::Duration::from_secs(20),
                worker.stdout.read_line(&mut resp_line),
            )
            .await
            {
                Ok(Ok(0)) | Ok(Err(_)) => {
                    *guard = None;
                    if attempt == 0 {
                        continue;
                    }
                    return Err(RpcError::new("Editor language worker exited unexpectedly."));
                }
                Err(_) => {
                    *guard = None;
                    return Err(RpcError::new("Editor language request timed out."));
                }
                Ok(Ok(_)) => {
                    let parsed: Value = serde_json::from_str(resp_line.trim())
                        .map_err(|e| RpcError::new(format!("Invalid worker JSON: {e}")))?;
                    if let Some(err) = parsed.get("error").and_then(Value::as_str) {
                        return Err(RpcError::new(err));
                    }
                    return Ok(parsed
                        .get("result")
                        .cloned()
                        .unwrap_or_else(|| json!({ "version": 0 })));
                }
            }
        }
        Err(RpcError::new("Editor language worker unavailable."))
    }
}
