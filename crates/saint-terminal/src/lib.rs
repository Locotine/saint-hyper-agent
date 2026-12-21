//! Native cross-platform PTY terminal manager backed by `portable-pty`.
//!
//! Replaces the TypeScript/node-pty `TerminalManager` in `apps/server`, with:
//! - Login-shell spawning (`zsh -l -o nopromptsp`, `bash -l`, fallback chain)
//! - Sanitized child environments (strips leaked server/host env vars)
//! - Live GitLab loopback shim shell hooks (`_saint_sync_gitlab_env`)
//! - UTF-8 boundary-safe streaming decode across PTY read boundaries
//! - Non-blocking teardown outside locks and reliable `child.wait()` exit status
//! - `onlyIfIdle` subprocess checks, `restarted` and `activity` events, and
//!   per-session backpressure with watchdog recovery.

use std::{
    collections::HashMap,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    time::Duration,
};

use chrono::Utc;
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::broadcast;

const MAX_HISTORY_BYTES: usize = 256 * 1024;
const EVENT_CHANNEL_CAPACITY: usize = 4096;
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
    #[error("terminal is busy running a foreground process: {0}")]
    Busy(String),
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
    #[serde(default = "default_stream_output")]
    pub stream_output: bool,
}

fn default_cols() -> u16 {
    120
}
fn default_rows() -> u16 {
    32
}
fn default_stream_output() -> bool {
    true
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replay_preamble: Option<String>,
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
    #[serde(rename = "restarted")]
    Restarted {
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
    #[serde(rename = "activity")]
    Activity {
        #[serde(rename = "threadId")]
        thread_id: String,
        #[serde(rename = "terminalId")]
        terminal_id: String,
        #[serde(rename = "createdAt")]
        created_at: String,
        #[serde(rename = "hasRunningSubprocess")]
        has_running_subprocess: bool,
        #[serde(rename = "cliKind")]
        cli_kind: Option<String>,
        #[serde(rename = "agentState")]
        agent_state: Option<String>,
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

    fn wait_until_readable(&self) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while guard.paused && !guard.closed {
            let (next, timeout) = self
                .wake
                .wait_timeout(guard, OUTPUT_ACK_RESUME_TIMEOUT)
                .unwrap_or_else(|e| e.into_inner());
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
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.unacked_bytes = guard.unacked_bytes.saturating_add(bytes);
        if guard.ack_observed && guard.unacked_bytes >= OUTPUT_ACK_HIGH_WATERMARK {
            guard.paused = true;
        }
    }

    fn ack(&self, bytes: usize) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.ack_observed = true;
        guard.unacked_bytes = guard.unacked_bytes.saturating_sub(bytes);
        if guard.unacked_bytes <= OUTPUT_ACK_LOW_WATERMARK && guard.paused {
            guard.paused = false;
            self.wake.notify_all();
        }
    }

    fn close(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        guard.paused = false;
        self.wake.notify_all();
    }

    #[cfg(test)]
    fn snapshot(&self) -> (bool, usize, bool) {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (guard.ack_observed, guard.unacked_bytes, guard.paused)
    }
}

struct SessionTeardown {
    child: Option<Box<dyn Child + Send + Sync>>,
    temp_dirs: Vec<PathBuf>,
}

impl SessionTeardown {
    fn execute(mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        for dir in self.temp_dirs.drain(..) {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

struct SessionState {
    snapshot: TerminalSessionSnapshot,
    shell: Option<String>,
    env: Option<HashMap<String, String>>,
    stream_output: bool,
    writer: Option<Box<dyn Write + Send>>,
    master: Option<Box<dyn MasterPty + Send>>,
    child: Option<Box<dyn Child + Send + Sync>>,
    temp_dirs: Vec<PathBuf>,
    flow: Arc<OutputFlowControl>,
    /// TypeScript `lastOpenedAt`: archive cleanup keeps sessions opened after the archive.
    last_opened_at: std::time::SystemTime,
}

impl SessionState {
    fn detach_for_teardown(&mut self) -> SessionTeardown {
        self.flow.close();
        self.writer = None;
        self.master = None;
        SessionTeardown {
            child: self.child.take(),
            temp_dirs: std::mem::take(&mut self.temp_dirs),
        }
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
        self.open_internal(opts, false)
    }

    fn open_internal(
        &self,
        opts: TerminalOpenOptions,
        is_restart: bool,
    ) -> Result<TerminalSessionSnapshot, TerminalError> {
        let key = Self::key(&opts.thread_id, &opts.terminal_id);
        if !is_restart {
            let existing = self
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&key)
                .cloned();
            if let Some(existing) = existing {
                let mut st = existing.lock().unwrap_or_else(|e| e.into_inner());
                st.last_opened_at = std::time::SystemTime::now();
                if st.snapshot.status == "running" {
                    if opts.cols > 0
                        && opts.rows > 0
                        && (st.snapshot.cols != opts.cols || st.snapshot.rows != opts.rows)
                    {
                        if let Some(master) = &st.master {
                            let clamped_cols = opts.cols.clamp(20, 2000);
                            let clamped_rows = opts.rows.clamp(5, 1000);
                            let _ = master.resize(PtySize {
                                rows: clamped_rows,
                                cols: clamped_cols,
                                pixel_width: 0,
                                pixel_height: 0,
                            });
                            st.snapshot.cols = clamped_cols;
                            st.snapshot.rows = clamped_rows;
                        }
                    }
                    st.snapshot.has_running_subprocesses = st
                        .snapshot
                        .pid
                        .map(pid_has_running_children)
                        .unwrap_or(false);
                    return Ok(st.snapshot.clone());
                }
            }
        }

        let cwd_path = Path::new(&opts.cwd);
        if !cwd_path.is_dir() {
            return Err(TerminalError::Pty(format!(
                "Working directory does not exist: {}",
                opts.cwd
            )));
        }

        let pty_system = native_pty_system();
        let cols = opts.cols.clamp(20, 2000);
        let rows = opts.rows.clamp(5, 1000);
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
            .filter(|s| !s.trim().is_empty() && Path::new(s).exists())
            .unwrap_or_else(default_shell);

        let mut cmd = CommandBuilder::new(&shell_program);
        cmd.cwd(&opts.cwd);

        // Build clean, sanitized environment so Saint's server-internal env vars never
        // pollute user shells.
        cmd.env_clear();
        let mut merged_env = sanitized_base_env();
        merged_env.insert("TERM".to_string(), "xterm-256color".to_string());
        merged_env.insert("COLORTERM".to_string(), "truecolor".to_string());
        merged_env.insert("TERM_PROGRAM".to_string(), "saint".to_string());
        if let Some(extra_env) = &opts.env {
            for (k, v) in extra_env {
                merged_env.insert(k.clone(), v.clone());
            }
        }

        let mut temp_dirs: Vec<PathBuf> = Vec::new();
        configure_shell_args_and_hooks(&shell_program, &mut cmd, &mut merged_env, &mut temp_dirs);

        for (k, v) in &merged_env {
            cmd.env(k, v);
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

        let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let snapshot = TerminalSessionSnapshot {
            thread_id: opts.thread_id.clone(),
            terminal_id: opts.terminal_id.clone(),
            cwd: opts.cwd.clone(),
            status: "running".to_string(),
            pid,
            history: String::new(),
            replay_preamble: None,
            exit_code: None,
            exit_signal: None,
            updated_at: now.clone(),
            cols,
            rows,
            has_running_subprocesses: false,
            output_seq: 0,
        };

        let flow = Arc::new(OutputFlowControl::new());
        let stream_output = opts.stream_output;
        let session = Arc::new(Mutex::new(SessionState {
            snapshot: snapshot.clone(),
            shell: opts.shell,
            env: opts.env,
            stream_output,
            writer: Some(writer),
            master: Some(pair.master),
            child: Some(child),
            temp_dirs,
            flow: flow.clone(),
            last_opened_at: std::time::SystemTime::now(),
        }));

        let replaced_teardown = {
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(key, session.clone()).map(|prev| {
                prev.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .detach_for_teardown()
            })
        };
        if let Some(td) = replaced_teardown {
            std::thread::spawn(move || td.execute());
        }

        if is_restart {
            let _ = self.events.send(TerminalEvent::Restarted {
                thread_id: opts.thread_id.clone(),
                terminal_id: opts.terminal_id.clone(),
                created_at: now,
                snapshot: snapshot.clone(),
            });
        } else {
            let _ = self.events.send(TerminalEvent::Started {
                thread_id: opts.thread_id.clone(),
                terminal_id: opts.terminal_id.clone(),
                created_at: now,
                snapshot: snapshot.clone(),
            });
        }

        let events_tx = self.events.clone();
        let thread_id = opts.thread_id;
        let terminal_id = opts.terminal_id;
        let reader_session = Arc::downgrade(&session);
        let (chunk_tx, chunk_rx) = std::sync::mpsc::channel::<String>();
        let reader_flow = flow.clone();

        // PTY reader thread with UTF-8 boundary carry buffer so multi-byte sequences never split.
        std::thread::spawn(move || {
            let mut buf = [0u8; 16_384];
            let mut carry: Vec<u8> = Vec::with_capacity(8);
            loop {
                if !reader_flow.wait_until_readable() {
                    break;
                }
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => {
                        if !carry.is_empty() {
                            let tail = String::from_utf8_lossy(&carry).into_owned();
                            let _ = chunk_tx.send(tail);
                        }
                        break;
                    }
                    Ok(n) => {
                        carry.extend_from_slice(&buf[..n]);
                        let valid_len = match std::str::from_utf8(&carry) {
                            Ok(_) => carry.len(),
                            Err(err) => {
                                let valid = err.valid_up_to();
                                if err.error_len().is_some() {
                                    // Invalid byte sequence (not merely truncated at end): flush lossy.
                                    carry.len()
                                } else {
                                    valid
                                }
                            }
                        };
                        if valid_len > 0 {
                            let chunk = String::from_utf8_lossy(&carry[..valid_len]).into_owned();
                            carry.drain(..valid_len);
                            if chunk_tx.send(chunk).is_err() {
                                break;
                            }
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
                let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                let should_stream = {
                    let mut st = strong.lock().unwrap_or_else(|e| e.into_inner());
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
                    st.stream_output
                };
                if should_stream {
                    flow.note_emitted(byte_length);
                    let _ = events_tx.send(TerminalEvent::Output {
                        thread_id: thread_id.to_string(),
                        terminal_id: terminal_id.to_string(),
                        created_at: now,
                        data: chunk,
                        byte_length: Some(byte_length),
                    });
                }
                true
            };
            loop {
                let recv = if pending.is_empty() {
                    chunk_rx
                        .recv()
                        .map_err(|_| std::sync::mpsc::RecvTimeoutError::Disconnected)
                } else {
                    chunk_rx.recv_timeout(Duration::from_millis(12))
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
                // Take child out of lock before calling blocking `wait()`.
                let child_opt = {
                    let mut st = strong.lock().unwrap_or_else(|e| e.into_inner());
                    st.writer = None;
                    st.child.take()
                };
                let (exit_code, exit_signal) = match child_opt {
                    Some(mut child) => match child.wait() {
                        Ok(status) => {
                            let sig = status.signal().and_then(signal_name_to_number);
                            let code = if sig.is_some() {
                                None
                            } else {
                                Some(status.exit_code() as i32)
                            };
                            (code, sig)
                        }
                        Err(_) => (None, None),
                    },
                    None => (None, None),
                };
                let temp_dirs = {
                    let mut st = strong.lock().unwrap_or_else(|e| e.into_inner());
                    st.snapshot.status = "exited".to_string();
                    st.snapshot.exit_code = exit_code;
                    st.snapshot.exit_signal = exit_signal;
                    st.snapshot.has_running_subprocesses = false;
                    st.snapshot.updated_at =
                        Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                    std::mem::take(&mut st.temp_dirs)
                };
                for dir in temp_dirs {
                    let _ = std::fs::remove_dir_all(&dir);
                }
                let _ = events_tx.send(TerminalEvent::Exited {
                    thread_id,
                    terminal_id,
                    created_at: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                    exit_code,
                    exit_signal,
                });
            }
        });

        Ok(snapshot)
    }

    pub fn write(&self, thread_id: &str, terminal_id: &str, data: &str) -> Result<(), TerminalError> {
        self.write_with_options(thread_id, terminal_id, data, false)
    }

    pub fn write_with_options(
        &self,
        thread_id: &str,
        terminal_id: &str,
        data: &str,
        only_if_idle: bool,
    ) -> Result<(), TerminalError> {
        let key = Self::key(thread_id, terminal_id);
        let session = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned()
            .ok_or_else(|| TerminalError::NotFound(terminal_id.to_string()))?;
        let mut st = session.lock().unwrap_or_else(|e| e.into_inner());
        if only_if_idle {
            if let Some(pid) = st.snapshot.pid {
                if pid_has_running_children(pid) {
                    return Err(TerminalError::Busy(terminal_id.to_string()));
                }
            }
        }
        let writer = st
            .writer
            .as_mut()
            .ok_or_else(|| TerminalError::Pty("terminal stdin is closed".to_string()))?;
        writer.write_all(data.as_bytes())?;
        writer.flush()?;
        Ok(())
    }

    pub fn ack_output(
        &self,
        thread_id: &str,
        terminal_id: &str,
        bytes: usize,
    ) -> Result<(), TerminalError> {
        let key = Self::key(thread_id, terminal_id);
        let flow = {
            let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .get(&key)
                .map(|s| s.lock().unwrap_or_else(|e| e.into_inner()).flow.clone())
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
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned()
            .ok_or_else(|| TerminalError::NotFound(terminal_id.to_string()))?;
        let mut st = session.lock().unwrap_or_else(|e| e.into_inner());
        let clamped_cols = cols.clamp(20, 2000);
        let clamped_rows = rows.clamp(5, 1000);
        if let Some(master) = &st.master {
            master
                .resize(PtySize {
                    rows: clamped_rows,
                    cols: clamped_cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .map_err(|e| TerminalError::Pty(e.to_string()))?;
            st.snapshot.cols = clamped_cols;
            st.snapshot.rows = clamped_rows;
            st.snapshot.updated_at =
                Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        }
        Ok(())
    }

    pub fn clear(&self, thread_id: &str, terminal_id: &str) -> Result<(), TerminalError> {
        let key = Self::key(thread_id, terminal_id);
        if let Some(session) = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned()
        {
            let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            {
                let mut st = session.lock().unwrap_or_else(|e| e.into_inner());
                st.snapshot.history.clear();
                st.snapshot.updated_at = now.clone();
            }
            let _ = self.events.send(TerminalEvent::Cleared {
                thread_id: thread_id.to_string(),
                terminal_id: terminal_id.to_string(),
                created_at: now,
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
        self.restart_with_env(thread_id, terminal_id, cwd_override, cols, rows, None)
    }

    pub fn restart_with_env(
        &self,
        thread_id: &str,
        terminal_id: &str,
        cwd_override: Option<String>,
        cols: Option<u16>,
        rows: Option<u16>,
        env_override: Option<HashMap<String, String>>,
    ) -> Result<TerminalSessionSnapshot, TerminalError> {
        let key = Self::key(thread_id, terminal_id);
        let (cwd, shell, env, old_cols, old_rows, stream_output, teardown) = {
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = guard.remove(&key) {
                let mut st = prev.lock().unwrap_or_else(|e| e.into_inner());
                (
                    st.snapshot.cwd.clone(),
                    st.shell.clone(),
                    st.env.clone(),
                    st.snapshot.cols,
                    st.snapshot.rows,
                    st.stream_output,
                    Some(st.detach_for_teardown()),
                )
            } else {
                (
                    cwd_override.clone().unwrap_or_else(|| ".".to_string()),
                    None,
                    None,
                    default_cols(),
                    default_rows(),
                    true,
                    None,
                )
            }
        };
        if let Some(td) = teardown {
            std::thread::spawn(move || td.execute());
        }
        let merged_env = match (env, env_override) {
            (Some(mut base), Some(over)) => {
                base.extend(over);
                Some(base)
            }
            (None, Some(over)) => Some(over),
            (base, None) => base,
        };
        self.open_internal(
            TerminalOpenOptions {
                thread_id: thread_id.to_string(),
                terminal_id: terminal_id.to_string(),
                cwd: cwd_override.unwrap_or(cwd),
                shell,
                cols: cols.unwrap_or(old_cols),
                rows: rows.unwrap_or(old_rows),
                env: merged_env,
                initial_command: None,
                stream_output,
            },
            true,
        )
    }

    pub fn close(&self, thread_id: &str, terminal_id: Option<&str>) -> Result<(), TerminalError> {
        self.close_with_options(thread_id, terminal_id, false)
    }

    pub fn close_with_options(
        &self,
        thread_id: &str,
        terminal_id: Option<&str>,
        only_if_idle: bool,
    ) -> Result<(), TerminalError> {
        if only_if_idle && terminal_id.is_none() {
            return Err(TerminalError::Pty(
                "onlyIfIdle close requires an explicit terminalId".to_string(),
            ));
        }
        let mut teardowns: Vec<SessionTeardown> = Vec::new();
        {
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(tid) = terminal_id {
                let key = Self::key(thread_id, tid);
                if only_if_idle {
                    if let Some(session) = guard.get(&key) {
                        let st = session.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(pid) = st.snapshot.pid {
                            if pid_has_running_children(pid) {
                                return Err(TerminalError::Busy(tid.to_string()));
                            }
                        }
                    }
                }
                if let Some(session) = guard.remove(&key) {
                    teardowns.push(
                        session
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .detach_for_teardown(),
                    );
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
                        teardowns.push(
                            session
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .detach_for_teardown(),
                        );
                    }
                }
            }
        }
        for td in teardowns {
            std::thread::spawn(move || td.execute());
        }
        Ok(())
    }

    /// TypeScript `closeSessionsOpenedAtOrBefore`: closes the thread's sessions last opened
    /// at or before `cutoff`, so a session a restore opened since survives. Returns how many
    /// sessions closed.
    pub fn close_sessions_opened_at_or_before(
        &self,
        thread_id: &str,
        cutoff: std::time::SystemTime,
    ) -> usize {
        let prefix = format!("{thread_id}\0");
        let teardowns: Vec<SessionTeardown> = {
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<String> = guard
                .iter()
                .filter(|(key, session)| {
                    key.starts_with(&prefix)
                        && session
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .last_opened_at
                            <= cutoff
                })
                .map(|(key, _)| key.clone())
                .collect();
            keys.iter()
                .filter_map(|key| guard.remove(key))
                .map(|session| {
                    session
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .detach_for_teardown()
                })
                .collect()
        };
        let closed = teardowns.len();
        for td in teardowns {
            std::thread::spawn(move || td.execute());
        }
        closed
    }

    pub fn close_all(&self) {
        let teardowns: Vec<SessionTeardown> = {
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .drain()
                .map(|(_, session)| {
                    session
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .detach_for_teardown()
                })
                .collect()
        };
        for td in teardowns {
            td.execute();
        }
    }

    pub fn list_snapshots(&self) -> Vec<TerminalSessionSnapshot> {
        let sessions: Vec<Arc<Mutex<SessionState>>> = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        sessions
            .into_iter()
            .map(|s| s.lock().unwrap_or_else(|e| e.into_inner()).snapshot.clone())
            .collect()
    }
}

/// Environment the server inherits from its launcher (desktop sidecar vars, auth and shutdown
/// tokens, dev-server ports) that must not reach terminals or agent-run processes.
pub fn should_strip_env_key(key: &str) -> bool {
    if key.starts_with("SAINT_GITLAB_SHIM_") {
        return false;
    }
    if key.starts_with("SAINT_")
        || key.starts_with("VITE_")
        || key.starts_with("GHOSTTY_")
        || key.starts_with("ITERM_")
        || key.starts_with("KITTY_")
        || key.starts_with("WEZTERM_")
        || key.starts_with("TERMINFO")
    {
        return true;
    }
    matches!(key, "PORT" | "NO_COLOR" | "CLAUDECODE" | "ELECTRON_RUN_AS_NODE")
}

fn sanitized_base_env() -> HashMap<String, String> {
    std::env::vars()
        .filter(|(k, _)| !should_strip_env_key(k))
        .collect()
}

fn configure_shell_args_and_hooks(
    shell_program: &str,
    cmd: &mut CommandBuilder,
    env: &mut HashMap<String, String>,
    temp_dirs: &mut Vec<PathBuf>,
) {
    #[cfg(windows)]
    {
        let _ = (shell_program, cmd, env, temp_dirs);
    }

    #[cfg(not(windows))]
    {
        let shell_name = Path::new(shell_program)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        let has_gitlab_shim = env.contains_key("SAINT_GITLAB_SHIM_URL")
            && env.contains_key("SAINT_GITLAB_SHIM_TOKEN");

        match shell_name.as_str() {
            "zsh" => {
                cmd.args(["-l", "-o", "nopromptsp"]);
                if has_gitlab_shim {
                    if let Some(zdotdir) = create_zsh_hook_dir(env.get("ZDOTDIR").cloned()) {
                        if let Some(orig) = env.get("ZDOTDIR").cloned() {
                            env.insert("SAINT_ORIG_ZDOTDIR".to_string(), orig);
                        }
                        env.insert("ZDOTDIR".to_string(), zdotdir.to_string_lossy().to_string());
                        temp_dirs.push(zdotdir);
                    }
                }
            }
            "bash" => {
                cmd.arg("-l");
                if has_gitlab_shim {
                    let sync_fn = bash_gitlab_sync_snippet();
                    let existing = env.get("PROMPT_COMMAND").cloned().unwrap_or_default();
                    let next = if existing.trim().is_empty() {
                        sync_fn
                    } else {
                        format!("{sync_fn}; {existing}")
                    };
                    env.insert("PROMPT_COMMAND".to_string(), next);
                }
            }
            "fish" => {
                cmd.arg("-l");
            }
            _ => {}
        }
    }
}

#[cfg(not(windows))]
fn bash_gitlab_sync_snippet() -> String {
    r#"_saint_sync_gitlab_env() { [ -n "$SAINT_GITLAB_SHIM_URL" ] && [ -n "$SAINT_GITLAB_SHIM_TOKEN" ] || return 0; local u="${SAINT_GITLAB_SHIM_URL%/env}/shell-env?since=${_SAINT_GITLAB_ENV_VER:-0}"; local out; if [ -n "$SAINT_GITLAB_SHIM_SCOPE" ]; then out="$(curl -fsS --max-time 1 -H "Authorization: Bearer $SAINT_GITLAB_SHIM_TOKEN" -H "X-Saint-Client-Scope: $SAINT_GITLAB_SHIM_SCOPE" "$u" 2>/dev/null || true)"; else out="$(curl -fsS --max-time 1 -H "Authorization: Bearer $SAINT_GITLAB_SHIM_TOKEN" "$u" 2>/dev/null || true)"; fi; [ -n "$out" ] && eval "$out"; }; _saint_sync_gitlab_env"#.to_string()
}

#[cfg(not(windows))]
fn create_zsh_hook_dir(orig_zdotdir: Option<String>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("saint-zdotdir-{}-{seq}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));

    let orig_base = orig_zdotdir.unwrap_or_else(|| "$HOME".to_string());
    for rc in [".zshenv", ".zprofile", ".zlogin"] {
        let content = format!(
            "if [ -f \"{orig_base}/{rc}\" ]; then source \"{orig_base}/{rc}\"; fi\n"
        );
        let _ = std::fs::write(dir.join(rc), content);
    }
    let zshrc = format!(
        r#"if [ -f "{orig_base}/.zshrc" ]; then
  ZDOTDIR="{orig_base}" source "{orig_base}/.zshrc"
fi
if [ -n "$SAINT_ORIG_ZDOTDIR" ]; then
  export ZDOTDIR="$SAINT_ORIG_ZDOTDIR"
else
  unset ZDOTDIR
fi
_saint_sync_gitlab_env() {{
  [ -n "$SAINT_GITLAB_SHIM_URL" ] && [ -n "$SAINT_GITLAB_SHIM_TOKEN" ] || return 0
  local u="${{SAINT_GITLAB_SHIM_URL%/env}}/shell-env?since=${{_SAINT_GITLAB_ENV_VER:-0}}"
  local out=""
  if command -v curl >/dev/null 2>&1; then
    if [ -n "$SAINT_GITLAB_SHIM_SCOPE" ]; then
      out="$(curl -fsS --max-time 1 -H "Authorization: Bearer $SAINT_GITLAB_SHIM_TOKEN" -H "X-Saint-Client-Scope: $SAINT_GITLAB_SHIM_SCOPE" "$u" 2>/dev/null || true)"
    else
      out="$(curl -fsS --max-time 1 -H "Authorization: Bearer $SAINT_GITLAB_SHIM_TOKEN" "$u" 2>/dev/null || true)"
    fi
  fi
  [ -n "$out" ] && eval "$out"
}}
autoload -Uz add-zsh-hook 2>/dev/null || true
if typeset -f add-zsh-hook >/dev/null 2>&1; then
  add-zsh-hook precmd _saint_sync_gitlab_env
  add-zsh-hook preexec _saint_sync_gitlab_env
fi
_saint_sync_gitlab_env
"#
    );
    let _ = std::fs::write(dir.join(".zshrc"), zshrc);
    Some(dir)
}

fn pid_has_running_children(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        if let Ok(entries) = std::fs::read_dir("/proc") {
            let ppid_marker = format!("PPid:\t{pid}");
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(s) = name.to_str() else { continue };
                if !s.bytes().all(|b| b.is_ascii_digit()) {
                    continue;
                }
                if let Ok(status) = std::fs::read_to_string(entry.path().join("status")) {
                    if status.lines().any(|l| l.trim() == ppid_marker) {
                        return true;
                    }
                }
            }
        }
        false
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("pgrep")
            .args(["-P", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        false
    }
}

fn signal_name_to_number(name: &str) -> Option<i32> {
    let upper = name.trim().to_ascii_uppercase();
    let trimmed = upper.strip_prefix("SIG").unwrap_or(&upper);
    match trimmed {
        "HUP" => Some(1),
        "INT" => Some(2),
        "QUIT" => Some(3),
        "ILL" => Some(4),
        "TRAP" => Some(5),
        "ABRT" => Some(6),
        "BUS" => Some(7),
        "FPE" => Some(8),
        "KILL" => Some(9),
        "SEGV" => Some(11),
        "PIPE" => Some(13),
        "ALRM" => Some(14),
        "TERM" => Some(15),
        _ => trimmed.parse::<i32>().ok(),
    }
}

fn default_shell() -> String {
    #[cfg(windows)]
    {
        std::env::var("COMSPEC").unwrap_or_else(|_| "powershell.exe".to_string())
    }
    #[cfg(not(windows))]
    {
        if let Ok(shell) = std::env::var("SHELL") {
            let trimmed = shell.trim();
            if !trimmed.is_empty() && Path::new(trimmed).exists() {
                return trimmed.to_string();
            }
        }
        for candidate in ["/bin/zsh", "/bin/bash", "/usr/bin/bash", "/bin/sh"] {
            if Path::new(candidate).exists() {
                return candidate.to_string();
            }
        }
        "/bin/sh".to_string()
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
                stream_output: true,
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
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut collected = String::new();
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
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
    fn archive_cleanup_closes_only_sessions_opened_before_the_cutoff() {
        let mgr = TerminalManager::new();
        let open = |terminal_id: &str| {
            mgr.open(TerminalOpenOptions {
                thread_id: "t-arch".to_string(),
                terminal_id: terminal_id.to_string(),
                cwd: std::env::temp_dir().to_string_lossy().to_string(),
                shell: None,
                cols: 80,
                rows: 24,
                env: None,
                initial_command: None,
                stream_output: false,
            })
            .expect("open pty");
        };
        open("old");
        std::thread::sleep(Duration::from_millis(20));
        let cutoff = std::time::SystemTime::now();
        std::thread::sleep(Duration::from_millis(20));
        open("new");
        assert_eq!(mgr.close_sessions_opened_at_or_before("t-arch", cutoff), 1);
        let left: Vec<String> = mgr
            .list_snapshots()
            .into_iter()
            .filter(|s| s.thread_id == "t-arch")
            .map(|s| s.terminal_id)
            .collect();
        assert_eq!(left, vec!["new".to_string()]);
        mgr.close("t-arch", None).expect("close");
    }

    #[test]
    fn output_flow_control_pauses_at_high_watermark_and_resumes_on_ack() {
        let flow = OutputFlowControl::new();
        flow.note_emitted(OUTPUT_ACK_HIGH_WATERMARK + 64);
        assert_eq!(
            flow.snapshot(),
            (false, OUTPUT_ACK_HIGH_WATERMARK + 64, false)
        );

        flow.ack(OUTPUT_ACK_HIGH_WATERMARK + 64);
        assert_eq!(flow.snapshot(), (true, 0, false));
        flow.note_emitted(OUTPUT_ACK_HIGH_WATERMARK);
        assert_eq!(flow.snapshot(), (true, OUTPUT_ACK_HIGH_WATERMARK, true));

        flow.ack(64 * 1024);
        assert!(flow.snapshot().2);

        flow.ack(OUTPUT_ACK_HIGH_WATERMARK - 64 * 1024 - OUTPUT_ACK_LOW_WATERMARK);
        assert!(!flow.snapshot().2);
    }

    #[test]
    fn strips_leaked_saint_and_host_env_but_preserves_gitlab_shim_env() {
        assert!(should_strip_env_key("SAINT_AUTH_TOKEN"));
        assert!(should_strip_env_key("VITE_WS_URL"));
        assert!(should_strip_env_key("PORT"));
        assert!(should_strip_env_key("NO_COLOR"));
        assert!(should_strip_env_key("ITERM_SESSION_ID"));
        assert!(!should_strip_env_key("SAINT_GITLAB_SHIM_URL"));
        assert!(!should_strip_env_key("SAINT_GITLAB_SHIM_TOKEN"));
        assert!(!should_strip_env_key("PATH"));
    }
}
