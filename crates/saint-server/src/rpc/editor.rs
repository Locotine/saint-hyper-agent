//! Native `editor.intelligence` service backed by an embedded persistent
//! TypeScript Language Service worker (`editor_ts_worker.mjs`).

use std::{
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{Mutex, OwnedMutexGuard},
};

use crate::rpc_ws::RpcError;

const TS_WORKER_SOURCE: &str = include_str!("editor_ts_worker.mjs");

struct WorkerProcess {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    _script_path: std::path::PathBuf,
}

/// How long a request waits for its answer.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// A worker that is silent for this long is stopped.
const STUCK_AFTER: Duration = Duration::from_secs(120);

#[derive(Clone, Default)]
pub struct EditorIntelligenceRuntime {
    worker: Arc<Mutex<Option<WorkerProcess>>>,
    next_id: Arc<AtomicU64>,
    /// The latest request took longer than its caller waited.
    late: Arc<AtomicBool>,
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
        self.request_within(payload, REQUEST_TIMEOUT).await
    }

    /// Like [`Self::request`], for a caller that can wait only for `limit`. The worker still
    /// finishes a request it began: loading a large project takes longer than most callers
    /// wait, and stopping it would make the next one start over.
    pub async fn request_within(&self, payload: Value, limit: Duration) -> Result<Value, RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let line = format!("{}\n", json!({ "id": id, "payload": payload }));
        let answer = async {
            let worker = self.worker.clone().lock_owned().await;
            tokio::spawn(Self::exchange(worker, line)).await
        };
        let answer = tokio::time::timeout(limit, answer).await;
        self.late.store(answer.is_err(), Ordering::Relaxed);
        match answer {
            Ok(Ok(answer)) => answer,
            Ok(Err(error)) => Err(RpcError::new(format!(
                "Editor language request failed: {error}"
            ))),
            Err(_) => Err(RpcError::new("Editor language request timed out.")),
        }
    }

    /// Whether the worker is still at a request that its caller gave up on.
    pub fn is_behind(&self) -> bool {
        self.late.load(Ordering::Relaxed) && self.worker.try_lock().is_err()
    }

    /// Makes every request wait until the result is dropped.
    #[cfg(test)]
    pub async fn keep_busy(&self) -> impl Drop {
        self.worker.clone().lock_owned().await
    }

    async fn exchange(
        mut guard: OwnedMutexGuard<Option<WorkerProcess>>,
        line: String,
    ) -> Result<Value, RpcError> {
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
            match tokio::time::timeout(STUCK_AFTER, worker.stdout.read_line(&mut resp_line)).await {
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
