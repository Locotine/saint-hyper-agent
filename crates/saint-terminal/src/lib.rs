//! Native cross-platform PTY terminal manager backed by `portable-pty`.
//!
//! Replaces the TypeScript/node-pty `TerminalManager` in `apps/server`.

use std::{
    collections::HashMap,
    io::{Read, Write},
    path::Path,
    sync::{Arc, Condvar, Mutex},
    time::Duration,
};

use chrono::Utc;
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::broadcast;

const MAX_HISTORY_BYTES: usize = 256 * 1024;
const EVENT_CHANNEL_CAPACITY: usize = 512;
/// Backpressure thresholds matching the legacy TypeScript `TerminalManager`:
/// pause PTY reads once unacknowledged bytes exceed high watermark, resume
/// once `ack_output` drains below low watermark (with a watchdog so a silent
/// client can never wedge a PTY indefinitely).
const OUTPUT_ACK_HIGH_WATERMARK: usize = 512 * 1024;
const OUTPUT_ACK_LOW_WATERMARK: usize = 128 * 1024;
const OUTPUT_ACK_RESUME_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Error)]
pub enum TerminalError {
    #[error("terminal not found: {0}")]
    NotFound(String),
    #[error("pty error: {0}")]
    Pty(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalOpenOptions {
    pub thread_id: String,
    pub terminal_id: String,
    pub cwd: String,
    #[serde(default)]
    pub shell: Option<String>,
    #[serde(default = "default_cols")]
    pub cols: u16,
    #[serde(default = "default_rows")]
    pub rows: u16,
    #[serde(default)]
    pub env: Option<HashMap<String, String>>,
    #[serde(default)]
    pub initial_command: Option<String>,
}

fn default_cols() -> u16 {
    120
}
fn default_rows() -> u16 {
    32
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalSessionSnapshot {
    pub thread_id: String,
    pub terminal_id: String,
    pub cwd: String,
    pub status: String,
    pub pid: Option<u32>,
    pub history: String,
    pub exit_code: Option<i32>,
    pub exit_signal: Option<i32>,
    pub updated_at: String,
    pub cols: u16,
    pub rows: u16,
    pub has_running_subprocesses: bool,
    pub output_seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum TerminalEvent {
    #[serde(rename = "started")]
    Started {
        #[serde(rename = "threadId")]
        thread_id: String,
        #[serde(rename = "terminalId")]
        terminal_id: String,
        #[serde(rename = "createdAt")]
        created_at: String,
        snapshot: TerminalSessionSnapshot,
    },
    #[serde(rename = "output")]
    Output {
        #[serde(rename = "threadId")]
        thread_id: String,
        #[serde(rename = "terminalId")]
        terminal_id: String,
        #[serde(rename = "createdAt")]
        created_at: String,
        data: String,
        #[serde(rename = "byteLength", skip_serializing_if = "Option::is_none")]
        byte_length: Option<usize>,
    },
    #[serde(rename = "exited")]
    Exited {
        #[serde(rename = "threadId")]
        thread_id: String,
        #[serde(rename = "terminalId")]
        terminal_id: String,
        #[serde(rename = "createdAt")]
        created_at: String,
        #[serde(rename = "exitCode")]
        exit_code: Option<i32>,
        #[serde(rename = "exitSignal")]
        exit_signal: Option<i32>,
    },
    #[serde(rename = "cleared")]
    Cleared {
        #[serde(rename = "threadId")]
        thread_id: String,
        #[serde(rename = "terminalId")]
        terminal_id: String,
        #[serde(rename = "createdAt")]
        created_at: String,
    },
    #[serde(rename = "error")]
    Error {
        #[serde(rename = "threadId")]
        thread_id: String,
        #[serde(rename = "terminalId")]
        terminal_id: String,
        #[serde(rename = "createdAt")]
        created_at: String,
        message: String,
    },
}

#[derive(Default)]
struct OutputFlowState {
    ack_observed: bool,
    unacked_bytes: usize,
    paused: bool,
    closed: bool,
}

struct OutputFlowControl {
    state: Mutex<OutputFlowState>,
    wake: Condvar,
}

impl OutputFlowControl {
    fn new() -> Self {
        Self {
            state: Mutex::new(OutputFlowState::default()),
            wake: Condvar::new(),
        }
    }

    /// Blocks the PTY reader thread while backpressure is active, with a
    /// watchdog timeout so a disconnected or non-acking client cannot deadlock.
    fn wait_until_readable(&self) -> bool {
        let mut guard = self.state.lock().unwrap();
        while guard.paused && !guard.closed {
            let (next, timeout) = self
                .wake
                .wait_timeout(guard, OUTPUT_ACK_RESUME_TIMEOUT)
                .unwrap();
            guard = next;
            if timeout.timed_out() && guard.paused {
                guard.paused = false;
                guard.ack_observed = false;
                guard.unacked_bytes = 0;
            }
        }
        !guard.closed
    }

    fn note_emitted(&self, bytes: usize) {
        let mut guard = self.state.lock().unwrap();
        guard.unacked_bytes = guard.unacked_bytes.saturating_add(bytes);
        if guard.ack_observed && guard.unacked_bytes >= OUTPUT_ACK_HIGH_WATERMARK {
            guard.paused = true;
        }
    }

    fn ack(&self, bytes: usize) {
        let mut guard = self.state.lock().unwrap();
        guard.ack_observed = true;
        guard.unacked_bytes = guard.unacked_bytes.saturating_sub(bytes);
        if guard.unacked_bytes <= OUTPUT_ACK_LOW_WATERMARK && guard.paused {
            guard.paused = false;
            self.wake.notify_all();
        }
    }

    fn close(&self) {
        let mut guard = self.state.lock().unwrap();
        guard.closed = true;
        guard.paused = false;
        self.wake.notify_all();
    }

    #[cfg(test)]
    fn snapshot(&self) -> (bool, usize, bool) {
        let guard = self.state.lock().unwrap();
        (guard.ack_observed, guard.unacked_bytes, guard.paused)
    }
}

struct SessionState {
    snapshot: TerminalSessionSnapshot,
    shell: Option<String>,
    env: Option<HashMap<String, String>>,
    writer: Option<Box<dyn Write + Send>>,
    master: Option<Box<dyn MasterPty + Send>>,
    child: Option<Box<dyn Child + Send + Sync>>,
    flow: Arc<OutputFlowControl>,
}

impl SessionState {
    fn kill_process(&mut self) {
        self.flow.close();
        self.writer = None;
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.master = None;
    }
}

#[derive(Clone)]
pub struct TerminalManager {
    sessions: Arc<Mutex<HashMap<String, Arc<Mutex<SessionState>>>>>,
    events: broadcast::Sender<TerminalEvent>,
}

impl Default for TerminalManager {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalManager {
    pub fn new() -> Self {
        let (events, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        Self {
            sessions: Arc::new(Mutex::new(HashMap::new())),
            events,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<TerminalEvent> {
        self.events.subscribe()
    }

    fn key(thread_id: &str, terminal_id: &str) -> String {
        format!("{thread_id}\0{terminal_id}")
    }

    pub fn open(&self, opts: TerminalOpenOptions) -> Result<TerminalSessionSnapshot, TerminalError> {
        let key = Self::key(&opts.thread_id, &opts.terminal_id);
        {
            let guard = self.sessions.lock().unwrap();
            if let Some(existing) = guard.get(&key) {
                let mut st = existing.lock().unwrap();
                if st.snapshot.status == "running" {
                    if opts.cols > 0 && opts.rows > 0 && (st.snapshot.cols != opts.cols || st.snapshot.rows != opts.rows) {
                        if let Some(master) = &st.master {
                            let _ = master.resize(PtySize {
                                rows: opts.rows.max(4),
                                cols: opts.cols.max(20),
                                pixel_width: 0,
                                pixel_height: 0,
                            });
                            st.snapshot.cols = opts.cols;
                            st.snapshot.rows = opts.rows;
                        }
                    }
                    return Ok(st.snapshot.clone());
                }
            }
        }

        let pty_system = native_pty_system();
        let cols = opts.cols.max(20);
        let rows = opts.rows.max(4);
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| TerminalError::Pty(e.to_string()))?;

        let shell_program = opts
            .shell
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(default_shell);
        let mut cmd = CommandBuilder::new(&shell_program);
        if Path::new(&opts.cwd).is_dir() {
            cmd.cwd(&opts.cwd);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        if let Some(extra_env) = &opts.env {
            for (k, v) in extra_env {
                cmd.env(k, v);
            }
        }

        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| TerminalError::Pty(format!("failed to spawn {shell_program}: {e}")))?;
        let pid = child.process_id();
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| TerminalError::Pty(e.to_string()))?;
        let mut writer = pair
            .master
            .take_writer()
            .map_err(|e| TerminalError::Pty(e.to_string()))?;

        if let Some(initial) = &opts.initial_command {
            if !initial.is_empty() {
                let _ = writer.write_all(initial.as_bytes());
                let _ = writer.write_all(b"\r");
                let _ = writer.flush();
            }
        }

        let now = Utc::now().to_rfc3339();
        let snapshot = TerminalSessionSnapshot {
            thread_id: opts.thread_id.clone(),
            terminal_id: opts.terminal_id.clone(),
            cwd: opts.cwd.clone(),
            status: "running".to_string(),
            pid,
            history: String::new(),
            exit_code: None,
            exit_signal: None,
            updated_at: now.clone(),
            cols,
            rows,
            has_running_subprocesses: false,
            output_seq: 0,
        };

        let flow = Arc::new(OutputFlowControl::new());
        let session = Arc::new(Mutex::new(SessionState {
            snapshot: snapshot.clone(),
            shell: opts.shell,
            env: opts.env,
            writer: Some(writer),
            master: Some(pair.master),
            child: Some(child),
            flow: flow.clone(),
        }));

        {
            let mut guard = self.sessions.lock().unwrap();
            if let Some(prev) = guard.insert(key, session.clone()) {
                prev.lock().unwrap().kill_process();
            }
        }

        let _ = self.events.send(TerminalEvent::Started {
            thread_id: opts.thread_id.clone(),
            terminal_id: opts.terminal_id.clone(),
            created_at: now,
            snapshot: snapshot.clone(),
        });

        let events_tx = self.events.clone();
        let thread_id = opts.thread_id;
        let terminal_id = opts.terminal_id;
        let reader_session = Arc::downgrade(&session);
        let (chunk_tx, chunk_rx) = std::sync::mpsc::channel::<String>();
        let reader_flow = flow.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 16_384];
            loop {
                if !reader_flow.wait_until_readable() {
                    break;
                }
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let chunk = String::from_utf8_lossy(&buf[..n]).into_owned();
                        if chunk_tx.send(chunk).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        let flush_flow = flow;
        std::thread::spawn(move || {
            let mut pending = String::new();
            let flush = |pending: &mut String,
                         reader_session: &std::sync::Weak<Mutex<SessionState>>,
                         events_tx: &broadcast::Sender<TerminalEvent>,
                         flow: &OutputFlowControl,
                         thread_id: &str,
                         terminal_id: &str|
             -> bool {
                if pending.is_empty() {
                    return true;
                }
                let Some(strong) = reader_session.upgrade() else {
                    return false;
                };
                let chunk = std::mem::take(pending);
                let byte_length = chunk.len();
                let now = Utc::now().to_rfc3339();
                {
                    let mut st = strong.lock().unwrap();
                    st.snapshot.output_seq += 1;
                    st.snapshot.history.push_str(&chunk);
                    if st.snapshot.history.len() > MAX_HISTORY_BYTES {
                        let trim = st.snapshot.history.len() - MAX_HISTORY_BYTES;
                        let mut idx = trim;
                        while idx < st.snapshot.history.len()
                            && !st.snapshot.history.is_char_boundary(idx)
                        {
                            idx += 1;
                        }
                        st.snapshot.history.drain(..idx);
                    }
                    st.snapshot.updated_at = now.clone();
                }
                flow.note_emitted(byte_length);
                let _ = events_tx.send(TerminalEvent::Output {
                    thread_id: thread_id.to_string(),
                    terminal_id: terminal_id.to_string(),
                    created_at: now,
                    data: chunk,
                    byte_length: Some(byte_length),
                });
                true
            };
            loop {
                let recv = if pending.is_empty() {
                    chunk_rx
                        .recv()
                        .map_err(|_| std::sync::mpsc::RecvTimeoutError::Disconnected)
                } else {
                    chunk_rx.recv_timeout(std::time::Duration::from_millis(12))
                };
                match recv {
                    Ok(chunk) => {
                        pending.push_str(&chunk);
                        if pending.len() >= 32_768
                            && !flush(
                                &mut pending,
                                &reader_session,
                                &events_tx,
                                &flush_flow,
                                &thread_id,
                                &terminal_id,
                            )
                        {
                            break;
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        if !flush(
                            &mut pending,
                            &reader_session,
                            &events_tx,
                            &flush_flow,
                            &thread_id,
                            &terminal_id,
                        ) {
                            break;
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        let _ = flush(
                            &mut pending,
                            &reader_session,
                            &events_tx,
                            &flush_flow,
                            &thread_id,
                            &terminal_id,
                        );
                        break;
                    }
                }
            }
            if let Some(strong) = reader_session.upgrade() {
                let (exit_code, exit_signal) = {
                    let mut st = strong.lock().unwrap();
                    let code = st
                        .child
                        .as_mut()
                        .and_then(|c| c.try_wait().ok().flatten())
                        .map(|status| status.exit_code() as i32);
                    st.snapshot.status = "exited".to_string();
                    st.snapshot.exit_code = code;
                    st.snapshot.exit_signal = None;
                    st.snapshot.updated_at = Utc::now().to_rfc3339();
                    st.writer = None;
                    (code, None)
                };
                let _ = events_tx.send(TerminalEvent::Exited {
                    thread_id,
                    terminal_id,
                    created_at: Utc::now().to_rfc3339(),
                    exit_code,
                    exit_signal,
                });
            }
        });

        Ok(snapshot)
    }

    pub fn write(&self, thread_id: &str, terminal_id: &str, data: &str) -> Result<(), TerminalError> {
        let key = Self::key(thread_id, terminal_id);
        let session = self
            .sessions
            .lock()
            .unwrap()
            .get(&key)
            .cloned()
            .ok_or_else(|| TerminalError::NotFound(terminal_id.to_string()))?;
        let mut st = session.lock().unwrap();
        let writer = st
            .writer
            .as_mut()
            .ok_or_else(|| TerminalError::Pty("terminal stdin is closed".to_string()))?;
        writer.write_all(data.as_bytes())?;
        writer.flush()?;
        Ok(())
    }

    /// Acknowledges `bytes` of rendered PTY output, draining the unacked byte
    /// counter and resuming PTY reads once the backlog falls below the low
    /// watermark. Unknown sessions return `Ok(())` to match the legacy manager.
    pub fn ack_output(&self, thread_id: &str, terminal_id: &str, bytes: usize) -> Result<(), TerminalError> {
        let key = Self::key(thread_id, terminal_id);
        let flow = {
            let guard = self.sessions.lock().unwrap();
            guard.get(&key).map(|s| s.lock().unwrap().flow.clone())
        };
        if let Some(flow) = flow {
            flow.ack(bytes);
        }
        Ok(())
    }

    pub fn resize(
        &self,
        thread_id: &str,
        terminal_id: &str,
        cols: u16,
        rows: u16,
    ) -> Result<(), TerminalError> {
        let key = Self::key(thread_id, terminal_id);
        let session = self
            .sessions
            .lock()
            .unwrap()
            .get(&key)
            .cloned()
            .ok_or_else(|| TerminalError::NotFound(terminal_id.to_string()))?;
        let mut st = session.lock().unwrap();
        if let Some(master) = &st.master {
            master
                .resize(PtySize {
                    rows: rows.max(4),
                    cols: cols.max(20),
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .map_err(|e| TerminalError::Pty(e.to_string()))?;
            st.snapshot.cols = cols.max(20);
            st.snapshot.rows = rows.max(4);
            st.snapshot.updated_at = Utc::now().to_rfc3339();
        }
        Ok(())
    }

    pub fn clear(&self, thread_id: &str, terminal_id: &str) -> Result<(), TerminalError> {
        let key = Self::key(thread_id, terminal_id);
        if let Some(session) = self.sessions.lock().unwrap().get(&key).cloned() {
            let mut st = session.lock().unwrap();
            st.snapshot.history.clear();
            st.snapshot.updated_at = Utc::now().to_rfc3339();
            let _ = self.events.send(TerminalEvent::Cleared {
                thread_id: thread_id.to_string(),
                terminal_id: terminal_id.to_string(),
                created_at: Utc::now().to_rfc3339(),
            });
        }
        Ok(())
    }

    pub fn restart(
        &self,
        thread_id: &str,
        terminal_id: &str,
        cwd_override: Option<String>,
        cols: Option<u16>,
        rows: Option<u16>,
    ) -> Result<TerminalSessionSnapshot, TerminalError> {
        let key = Self::key(thread_id, terminal_id);
        let (cwd, shell, env, old_cols, old_rows) = {
            let mut guard = self.sessions.lock().unwrap();
            if let Some(prev) = guard.remove(&key) {
                let mut st = prev.lock().unwrap();
                let info = (
                    st.snapshot.cwd.clone(),
                    st.shell.clone(),
                    st.env.clone(),
                    st.snapshot.cols,
                    st.snapshot.rows,
                );
                st.kill_process();
                info
            } else {
                (
                    cwd_override.clone().unwrap_or_else(|| ".".to_string()),
                    None,
                    None,
                    default_cols(),
                    default_rows(),
                )
            }
        };
        self.open(TerminalOpenOptions {
            thread_id: thread_id.to_string(),
            terminal_id: terminal_id.to_string(),
            cwd: cwd_override.unwrap_or(cwd),
            shell,
            cols: cols.unwrap_or(old_cols),
            rows: rows.unwrap_or(old_rows),
            env,
            initial_command: None,
        })
    }

    pub fn close(&self, thread_id: &str, terminal_id: Option<&str>) -> Result<(), TerminalError> {
        let mut guard = self.sessions.lock().unwrap();
        if let Some(tid) = terminal_id {
            let key = Self::key(thread_id, tid);
            if let Some(session) = guard.remove(&key) {
                session.lock().unwrap().kill_process();
            }
        } else {
            let prefix = format!("{thread_id}\0");
            let keys: Vec<String> = guard
                .keys()
                .filter(|k| k.starts_with(&prefix))
                .cloned()
                .collect();
            for k in keys {
                if let Some(session) = guard.remove(&k) {
                    session.lock().unwrap().kill_process();
                }
            }
        }
        Ok(())
    }

    pub fn close_all(&self) {
        let mut guard = self.sessions.lock().unwrap();
        for (_, session) in guard.drain() {
            session.lock().unwrap().kill_process();
        }
    }

    pub fn list_snapshots(&self) -> Vec<TerminalSessionSnapshot> {
        self.sessions
            .lock()
            .unwrap()
            .values()
            .map(|s| s.lock().unwrap().snapshot.clone())
            .collect()
    }
}

fn default_shell() -> String {
    #[cfg(windows)]
    {
        std::env::var("COMSPEC").unwrap_or_else(|_| "powershell.exe".to_string())
    }
    #[cfg(not(windows))]
    {
        std::env::var("SHELL")
            .ok()
            .filter(|s| !s.trim().is_empty() && Path::new(s).exists())
            .unwrap_or_else(|| {
                if Path::new("/bin/bash").exists() {
                    "/bin/bash".to_string()
                } else {
                    "/bin/sh".to_string()
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn opens_writes_and_closes_real_pty() {
        let mgr = TerminalManager::new();
        let mut rx = mgr.subscribe();
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let snap = mgr
            .open(TerminalOpenOptions {
                thread_id: "t-pty".to_string(),
                terminal_id: "default".to_string(),
                cwd,
                shell: None,
                cols: 100,
                rows: 30,
                env: None,
                initial_command: None,
            })
            .expect("open pty");
        assert_eq!(snap.status, "running");
        assert!(snap.pid.is_some());

        #[cfg(windows)]
        mgr.write("t-pty", "default", "\x1b[1;1Recho SAINT_RUST_PTY_OK\r\n")
            .expect("write");
        #[cfg(not(windows))]
        mgr.write("t-pty", "default", "echo SAINT_RUST_PTY_OK\r")
            .expect("write");

        let mut saw_output = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut collected = String::new();
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv()).await {
                Ok(Ok(TerminalEvent::Output { data, .. })) => {
                    collected.push_str(&data);
                    if collected.contains("SAINT_RUST_PTY_OK") {
                        saw_output = true;
                        break;
                    }
                }
                Ok(Ok(_)) => {}
                Err(_) => continue,
                Ok(Err(_)) => break,
            }
        }
        assert!(saw_output, "expected PTY output, got: {collected:?}");
        mgr.resize("t-pty", "default", 140, 40).expect("resize");
        mgr.ack_output("t-pty", "default", 128).expect("ack output");
        mgr.clear("t-pty", "default").expect("clear");
        mgr.close("t-pty", Some("default")).expect("close");
    }

    #[test]
    fn output_flow_control_pauses_at_high_watermark_and_resumes_on_ack() {
        let flow = OutputFlowControl::new();
        // Before any ack is observed, high output does not stall headless readers.
        flow.note_emitted(OUTPUT_ACK_HIGH_WATERMARK + 64);
        assert_eq!(flow.snapshot(), (false, OUTPUT_ACK_HIGH_WATERMARK + 64, false));

        // Observing an ack enables flow control; crossing high watermark pauses.
        flow.ack(OUTPUT_ACK_HIGH_WATERMARK + 64);
        assert_eq!(flow.snapshot(), (true, 0, false));
        flow.note_emitted(OUTPUT_ACK_HIGH_WATERMARK);
        assert_eq!(flow.snapshot(), (true, OUTPUT_ACK_HIGH_WATERMARK, true));

        // Partial ack above low watermark keeps reads paused.
        flow.ack(64 * 1024);
        assert!(flow.snapshot().2);

        // Draining at or below low watermark resumes reads.
        flow.ack(OUTPUT_ACK_HIGH_WATERMARK - 64 * 1024 - OUTPUT_ACK_LOW_WATERMARK);
        assert!(!flow.snapshot().2);
    }
}
