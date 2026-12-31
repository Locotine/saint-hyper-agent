//! Native cross-platform PTY terminal manager backed by `portable-pty`.
//!
//! Replaces the TypeScript/node-pty `TerminalManager` in `apps/server`:
//! - [`output`] reads what a terminal prints: scrollback, agent reports and screen modes;
//! - [`identity`] and [`activity`] tell what runs in it;
//! - [`cursor`] answers the question a Windows console asks before it starts anything;
//! - [`managed`] holds the commands and shell startup files Saint adds;
//! - scrollback is saved, so a terminal opened after a restart shows what it had;
//! - one thread per manager saves scrollback and looks at the processes.

mod activity;
mod cursor;
pub mod identity;
pub mod managed;
mod output;

use std::{
    collections::HashMap,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard, Weak},
    time::{Duration, Instant},
};

use activity::Snapshot;
use cursor::Cursor;
use identity::CliKind;
use output::AgentEvent;

use chrono::Utc;
use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::broadcast;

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
    // The app opens the terminal again when it reads "not running" (`openPathInThreadTerminal.ts`).
    #[error("Terminal is not running for thread: {0}, terminal: {1}")]
    Unknown(String, String),
    #[error("The terminal is busy. Stop its command before running this action.")]
    Busy,
    #[error("Unable to verify terminal activity. The terminal was kept open.")]
    Unverified,
    #[error("{0}")]
    Refused(&'static str),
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
    /// `None` keeps what the terminal had, and streams a new one.
    #[serde(default)]
    pub stream_output: Option<bool>,
    /// Runs this instead of a shell, to sign in to a provider account.
    #[serde(skip)]
    pub sign_in: Option<SignIn>,
}

/// A sign-in to one account. It is run once: a terminal opened again shows how it ended.
#[derive(Debug, Clone)]
pub struct SignIn {
    pub account: String,
    pub program: String,
    pub args: Vec<String>,
    /// The whole environment, so that it cannot end up in another account.
    pub environment: HashMap<String, String>,
}

fn default_cols() -> u16 {
    120
}
fn default_rows() -> u16 {
    30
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

    /// A new viewer has not seen, and so will not acknowledge, what was sent before.
    fn reset(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.ack_observed = false;
        guard.unacked_bytes = 0;
        guard.paused = false;
        self.wake.notify_all();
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

/// The terminal commands type into when none is named.
const DEFAULT_TERMINAL: &str = "default";
const POLL: Duration = Duration::from_secs(1);
/// Between looks at the processes while nothing happens in any terminal.
const IDLE_POLL: Duration = Duration::from_secs(8);
const SAVE_DELAY: Duration = Duration::from_millis(250);
/// How long a coding agent that reports nothing counts as working after it printed, or was
/// typed to.
const AGENT_PRINTED: Duration = Duration::from_secs(30);
const AGENT_ASKED: Duration = Duration::from_secs(120);
/// A shell may not have started a command it was sent this recently.
const INPUT_SETTLES: Duration = Duration::from_secs(1);
#[cfg_attr(windows, allow(dead_code))]
const KILL_GRACE: Duration = Duration::from_secs(1);
/// What a program printed last may arrive this long after it ended.
const LAST_OUTPUT: Duration = Duration::from_millis(200);
const MAX_ENDED_SESSIONS: usize = 128;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        rows: rows.clamp(5, 1000),
        cols: cols.clamp(20, 2000),
        pixel_width: 0,
        pixel_height: 0,
    }
}

type Writer = Arc<Mutex<Option<Box<dyn Write + Send>>>>;

struct SessionState {
    /// Its `history` stays empty; [`SessionState::view`] fills it in.
    snapshot: TerminalSessionSnapshot,
    shell: Option<String>,
    env: Option<HashMap<String, String>>,
    /// The account it signs in to. Such a terminal is not saved or started again.
    sign_in: Option<String>,
    stream_output: bool,
    writer: Writer,
    cursor: Cursor,
    master: Option<Box<dyn MasterPty + Send>>,
    killer: Option<Box<dyn ChildKiller + Send + Sync>>,
    flow: Arc<OutputFlowControl>,
    /// Closed or replaced: what still happens to its process is nobody's news.
    detached: bool,
    /// TypeScript `lastOpenedAt`: archive cleanup keeps sessions opened after the archive.
    last_opened_at: std::time::SystemTime,
    reader: output::Reader,
    history: String,
    unsaved: bool,
    /// The command line being typed.
    typed: String,
    cli_kind: Option<CliKind>,
    /// The agent named by `cli_kind` has been seen among the processes.
    agent_seen: bool,
    /// What the agent itself last reported; from then on it is believed.
    agent_event: Option<AgentEvent>,
    busy: bool,
    last_input: Option<Instant>,
    last_output: Option<Instant>,
    last_text: String,
}

/// The end of a text without its colours, to tell new output from a screen drawn again.
fn plain_end(text: &str) -> String {
    let mut from = text.len().saturating_sub(4_096);
    while !text.is_char_boundary(from) {
        from += 1;
    }
    let mut plain = String::new();
    let mut chars = text[from..].chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            let ends: fn(char) -> bool = match chars.next() {
                Some('[') => |c| ('@'..='~').contains(&c),
                Some(']' | 'P' | '^' | '_') => |c| c == '\u{7}' || c == '\\',
                _ => continue,
            };
            chars.by_ref().find(|c| ends(*c));
        } else if !c.is_control() && !(c == ' ' && plain.ends_with(' ')) {
            plain.push(c);
        }
    }
    let extra = plain.chars().count().saturating_sub(256);
    plain.trim().chars().skip(extra).collect()
}

impl SessionState {
    fn is_running(&self) -> bool {
        self.snapshot.status == "running"
    }

    fn view(&self) -> TerminalSessionSnapshot {
        let mut view = self.snapshot.clone();
        view.history = output::capped(&self.history).to_string();
        view.has_running_subprocesses = self.busy;
        if self.is_running() {
            view.replay_preamble = self.reader.preamble();
        }
        view
    }

    fn agent_is_working(&self) -> bool {
        matches!(
            self.agent_event,
            Some(AgentEvent::Start | AgentEvent::PermissionRequest)
        )
    }

    fn activity(&self) -> TerminalEvent {
        let agent_state = match self.agent_event {
            Some(AgentEvent::Start) => Some("running"),
            Some(AgentEvent::PermissionRequest) => Some("attention"),
            Some(AgentEvent::Stop) => Some("review"),
            None => (self.busy && self.cli_kind.is_some()).then_some("running"),
        };
        TerminalEvent::Activity {
            thread_id: self.snapshot.thread_id.clone(),
            terminal_id: self.snapshot.terminal_id.clone(),
            created_at: now(),
            has_running_subprocess: self.busy,
            cli_kind: self.cli_kind.map(|kind| kind.as_str().to_string()),
            agent_state: agent_state.map(str::to_string),
        }
    }

    /// Whether an agent that reports nothing is likely working.
    fn agent_seems_busy(&self) -> bool {
        match (self.last_input, self.last_output) {
            (Some(input), Some(output)) if input > output => input.elapsed() <= AGENT_ASKED,
            (_, Some(output)) => output.elapsed() <= AGENT_PRINTED,
            (Some(input), None) => input.elapsed() <= AGENT_ASKED,
            (None, None) => false,
        }
    }

    /// Takes in what was printed, and says whether what runs here changed.
    fn printed(&mut self, data: &str) -> bool {
        let printed = self.reader.read(data);
        self.snapshot.output_seq += 1;
        self.snapshot.updated_at = now();
        if !printed.text.is_empty() {
            output::append(&mut self.history, &printed.text);
            self.unsaved = true;
            let text = plain_end(&printed.text);
            // An idle prompt drawn again is not work.
            if !text.is_empty() && text != self.last_text {
                self.last_output = Some(Instant::now());
                self.last_text = text;
            }
        }
        let Some(event) = printed.last_event else {
            return false;
        };
        let changed = self.agent_event != Some(event);
        self.agent_event = Some(event);
        self.busy = event != AgentEvent::Stop;
        if event == AgentEvent::Stop {
            self.cli_kind = None;
            self.agent_seen = false;
        }
        changed
    }

    /// Takes in what runs below the shell, and says whether that changed anything.
    fn looked_at(&mut self, seen: activity::Activity) -> bool {
        let agent_seen = self.agent_seen || (self.cli_kind.is_some() && seen.coding_agent);
        let ended = !seen.coding_agent && (agent_seen || !self.agent_seems_busy());
        let cli_kind = self.cli_kind.filter(|_| !ended);
        let busy = if self.agent_event.is_some() {
            self.agent_is_working() || seen.other
        } else if seen.coding_agent {
            seen.other || self.agent_seems_busy()
        } else {
            seen.running
        };
        let changed = (busy, cli_kind) != (self.busy, self.cli_kind);
        self.busy = busy;
        self.cli_kind = cli_kind;
        self.agent_seen = agent_seen && cli_kind.is_some();
        changed
    }

    fn ended(&mut self) {
        self.snapshot.status = "exited".to_string();
        self.snapshot.pid = None;
        self.snapshot.updated_at = now();
        self.master = None;
        self.killer = None;
        self.flow.close();
        self.reader = output::Reader::default();
        self.cli_kind = None;
        self.agent_seen = false;
        self.agent_event = None;
        self.busy = false;
    }

    /// Lets go of the terminal. What it ran is still to be stopped, away from any lock.
    fn detach(&mut self) -> Teardown {
        let teardown = Teardown {
            pid: self.snapshot.pid,
            killer: self.killer.take(),
            #[cfg(windows)]
            unanswered: self.cursor.answer_now(),
            writer: self.writer.clone(),
            _master: self.master.take(),
        };
        self.detached = true;
        self.ended();
        teardown
    }
}

struct Teardown {
    pid: Option<u32>,
    killer: Option<Box<dyn ChildKiller + Send + Sync>>,
    /// The console still waits to hear where the cursor is.
    #[cfg(windows)]
    unanswered: bool,
    /// Dropping it types an end of file: the shell would leave before what it runs is known.
    #[cfg_attr(not(windows), allow(dead_code))]
    writer: Writer,
    /// Closing it earlier would take the terminal away before its programs can end.
    _master: Option<Box<dyn MasterPty + Send>>,
}

impl Teardown {
    /// Stops the shell and everything below it: a server started in the background would
    /// otherwise keep its port.
    #[cfg(unix)]
    fn run(self) {
        let (Some(pid), Some(mut killer)) = (self.pid, self.killer) else {
            return;
        };
        let Some(before) = Snapshot::take() else {
            let _ = killer.kill();
            return;
        };
        let below = before.below(pid);
        activity::signal(&below, &before, libc::SIGTERM);
        // An interactive shell ignores SIGTERM. The waiting thread reaps it, so while it has
        // not ended, its pid is still its own.
        if let Ok(shell) = libc::pid_t::try_from(pid) {
            // SAFETY: sends a signal to the shell this terminal started.
            unsafe { libc::kill(shell, libc::SIGHUP) };
        }
        let deadline = Instant::now() + KILL_GRACE;
        while let Some(after) = Snapshot::take() {
            let shell_runs = before.runs_on(&after, pid);
            let left = below
                .iter()
                .any(|process| before.runs_on(&after, process.pid));
            if !shell_runs && !left {
                return;
            }
            if Instant::now() >= deadline {
                activity::signal(&below, &after, libc::SIGKILL);
                if shell_runs {
                    activity::signal(&after.below(pid), &after, libc::SIGKILL);
                    let _ = killer.kill();
                }
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[cfg(windows)]
    fn run(self) {
        use std::os::windows::process::CommandExt;
        if self.unanswered {
            cursor::answer(&self.writer);
        }
        let (Some(pid), Some(mut killer)) = (self.pid, self.killer) else {
            return;
        };
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
        let _ = std::process::Command::new(format!("{root}\\System32\\taskkill.exe"))
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            // CREATE_NO_WINDOW
            .creation_flags(0x0800_0000)
            .status();
        let _ = killer.kill();
    }
}

/// Wakes the thread that saves scrollback and looks at the processes.
#[derive(Default)]
struct Bell {
    rung: Mutex<bool>,
    wake: Condvar,
}

impl Bell {
    fn ring(&self) {
        *lock(&self.rung) = true;
        self.wake.notify_all();
    }

    /// Whether it rang within `timeout`.
    fn wait(&self, timeout: Duration) -> bool {
        let rung = lock(&self.rung);
        let waited = self.wake.wait_timeout_while(rung, timeout, |rung| !*rung);
        std::mem::take(&mut *waited.unwrap_or_else(|e| e.into_inner()).0)
    }
}

type Session = Arc<Mutex<SessionState>>;

struct Inner {
    sessions: Mutex<HashMap<String, Session>>,
    events: broadcast::Sender<TerminalEvent>,
    /// Held while a terminal starts or closes and while scrollback is written, so that a
    /// terminal is not started twice and what was deleted is not written again.
    changes: Mutex<()>,
    commands: Mutex<managed::Commands>,
    /// Where scrollback and Saint's own commands are kept; `None` keeps neither.
    folder: Option<PathBuf>,
    bell: Arc<Bell>,
    watching: std::sync::Once,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.bell.ring();
    }
}

#[derive(Clone)]
pub struct TerminalManager(Arc<Inner>);

impl Default for TerminalManager {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalManager {
    /// Terminals that leave nothing behind.
    pub fn new() -> Self {
        Self::with_folder(None)
    }

    /// Terminals whose scrollback is kept in `folder`.
    pub fn saved_in(folder: PathBuf) -> Self {
        Self::with_folder(Some(folder))
    }

    fn with_folder(folder: Option<PathBuf>) -> Self {
        Self(Arc::new(Inner {
            sessions: Mutex::default(),
            events: broadcast::channel(EVENT_CHANNEL_CAPACITY).0,
            changes: Mutex::default(),
            commands: Mutex::default(),
            folder,
            bell: Arc::default(),
            watching: std::sync::Once::new(),
        }))
    }

    pub fn subscribe(&self) -> broadcast::Receiver<TerminalEvent> {
        self.0.events.subscribe()
    }

    /// The commands terminals opened from now on find first.
    pub fn set_commands(&self, commands: managed::Commands) {
        *lock(&self.0.commands) = commands;
    }

    fn key(thread_id: &str, terminal_id: &str) -> String {
        format!("{thread_id}\0{terminal_id}")
    }

    fn session(&self, thread_id: &str, terminal_id: &str) -> Option<Session> {
        let key = Self::key(thread_id, terminal_id);
        lock(&self.0.sessions).get(&key).cloned()
    }

    fn known(&self, thread_id: &str, terminal_id: &str) -> Result<Session, TerminalError> {
        self.session(thread_id, terminal_id)
            .ok_or_else(|| TerminalError::Unknown(thread_id.to_string(), terminal_id.to_string()))
    }

    fn send(&self, event: TerminalEvent) {
        let _ = self.0.events.send(event);
    }

    pub fn open(
        &self,
        opts: TerminalOpenOptions,
    ) -> Result<TerminalSessionSnapshot, TerminalError> {
        let _changes = lock(&self.0.changes);
        let account = opts.sign_in.as_ref().map(|sign_in| &sign_in.account);
        let mut history = String::new();
        if let Some(session) = self.session(&opts.thread_id, &opts.terminal_id) {
            let mut st = lock(&session);
            if st.sign_in.as_ref() != account {
                return Err(TerminalError::Refused(
                    "A terminal cannot switch its authentication account.",
                ));
            }
            st.last_opened_at = std::time::SystemTime::now();
            if st.is_running() {
                st.stream_output = opts.stream_output.unwrap_or(st.stream_output);
                st.flow.reset();
                let size = size(opts.cols, opts.rows);
                if (st.snapshot.cols, st.snapshot.rows) != (size.cols, size.rows) {
                    if let Some(master) = &st.master {
                        let _ = master.resize(size);
                    }
                    (st.snapshot.cols, st.snapshot.rows) = (size.cols, size.rows);
                }
                return Ok(st.view());
            }
            // Opening a finished sign-in again shows it; it must not start another.
            if account.is_some() {
                return Ok(st.view());
            }
        } else if account.is_none() {
            history = self.0.load(&opts.thread_id, &opts.terminal_id);
            // The new shell writes below the old output, not into its last line.
            if !history.is_empty() && !history.ends_with('\n') {
                history.push_str("\x1b[0m\r\n");
            }
        }
        self.start(opts, history, false)
    }

    fn command(&self, opts: &TerminalOpenOptions) -> (CommandBuilder, String) {
        if let Some(sign_in) = &opts.sign_in {
            let mut cmd = CommandBuilder::new(&sign_in.program);
            cmd.args(&sign_in.args);
            cmd.env_clear();
            for (name, value) in &sign_in.environment {
                cmd.env(name, value);
            }
            cmd.env("TERM", "xterm-256color");
            cmd.env("COLORTERM", "truecolor");
            return (cmd, sign_in.program.clone());
        }
        let shell = opts
            .shell
            .clone()
            .filter(|s| !s.trim().is_empty() && Path::new(s).exists())
            .unwrap_or_else(default_shell);
        let mut cmd = CommandBuilder::new(&shell);
        // Build clean, sanitized environment so Saint's server-internal env vars never
        // pollute user shells.
        cmd.env_clear();
        let mut env = sanitized_base_env();
        env.insert("TERM".to_string(), "xterm-256color".to_string());
        env.insert("COLORTERM".to_string(), "truecolor".to_string());
        env.insert("TERM_PROGRAM".to_string(), "saint".to_string());
        env.extend(opts.env.clone().unwrap_or_default());
        let installed = self.0.folder.as_ref().map(|folder| {
            managed::install(folder, &lock(&self.0.commands)).unwrap_or_else(|error| {
                tracing::warn!(%error, "Could not prepare Saint's terminal commands");
                managed::Installed::default()
            })
        });
        prepare_shell(&shell, &mut cmd, &mut env, &installed.unwrap_or_default());
        for (name, value) in &env {
            cmd.env(name, value);
        }
        (cmd, shell)
    }

    /// Starts a terminal in place of the one with its name, if any. `changes` must be held.
    fn start(
        &self,
        opts: TerminalOpenOptions,
        history: String,
        is_restart: bool,
    ) -> Result<TerminalSessionSnapshot, TerminalError> {
        let cwd = Path::new(&opts.cwd);
        if !cwd.is_dir() {
            let problem = if cwd.exists() {
                "is not a directory"
            } else {
                "does not exist"
            };
            let message = format!("Terminal cwd {problem}: {}", opts.cwd);
            return Err(TerminalError::Pty(message));
        }
        let size = size(opts.cols, opts.rows);
        let pair = native_pty_system()
            .openpty(size)
            .map_err(|e| TerminalError::Pty(e.to_string()))?;
        let (mut cmd, program) = self.command(&opts);
        cmd.cwd(&opts.cwd);
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| TerminalError::Pty(e.to_string()))?;
        let mut writer = pair
            .master
            .take_writer()
            .map_err(|e| TerminalError::Pty(e.to_string()))?;
        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| TerminalError::Pty(format!("failed to spawn {program}: {e}")))?;
        drop(pair.slave);
        let mut cursor = Cursor::new(cfg!(windows));
        if !opts.stream_output.unwrap_or(true) && cursor.answer_now() {
            // Nobody sees the question, so nobody else answers it.
            let _ = writer.write_all(cursor::ANSWER.as_bytes());
            cursor = Cursor::Known;
        }
        if let Some(initial) = opts.initial_command.filter(|text| !text.is_empty()) {
            let _ = writer.write_all(format!("{initial}\r").as_bytes());
            let _ = writer.flush();
        }

        let named_kind = opts
            .env
            .as_ref()
            .and_then(|env| env.get("SAINT_TERMINAL_CLI_KIND"));
        let snapshot = TerminalSessionSnapshot {
            thread_id: opts.thread_id.clone(),
            terminal_id: opts.terminal_id.clone(),
            cwd: opts.cwd,
            status: "running".to_string(),
            pid: child.process_id(),
            history: String::new(),
            replay_preamble: None,
            exit_code: None,
            exit_signal: None,
            updated_at: now(),
            cols: size.cols,
            rows: size.rows,
            has_running_subprocesses: false,
            output_seq: 0,
        };
        let flow = Arc::new(OutputFlowControl::new());
        let stream_output = opts.stream_output.unwrap_or(true);
        let state = SessionState {
            snapshot,
            shell: opts.shell,
            sign_in: opts.sign_in.map(|sign_in| sign_in.account),
            stream_output,
            writer: Arc::new(Mutex::new(Some(writer))),
            cursor,
            master: Some(pair.master),
            killer: Some(child.clone_killer()),
            flow: flow.clone(),
            detached: false,
            last_opened_at: std::time::SystemTime::now(),
            reader: output::Reader::default(),
            // What an ended terminal had is gone from here on.
            unsaved: history.is_empty(),
            history,
            typed: String::new(),
            cli_kind: named_kind.and_then(|kind| CliKind::parse(kind)),
            env: opts.env,
            agent_seen: false,
            agent_event: None,
            busy: false,
            last_input: None,
            last_output: None,
            last_text: String::new(),
        };
        let view = state.view();
        let activity = state.cli_kind.is_some().then(|| state.activity());
        let session = Arc::new(Mutex::new(state));

        let key = Self::key(&opts.thread_id, &opts.terminal_id);
        let replaced = lock(&self.0.sessions).insert(key, session.clone());
        if let Some(replaced) = replaced {
            let teardown = lock(&replaced).detach();
            std::thread::spawn(move || teardown.run());
        }
        let (thread_id, terminal_id) = (opts.thread_id, opts.terminal_id);
        let (created_at, snapshot) = (now(), view.clone());
        self.send(if is_restart {
            TerminalEvent::Restarted {
                thread_id,
                terminal_id,
                created_at,
                snapshot,
            }
        } else {
            TerminalEvent::Started {
                thread_id,
                terminal_id,
                created_at,
                snapshot,
            }
        });
        if let Some(activity) = activity {
            self.send(activity);
        }

        let (chunk_tx, chunk_rx) = std::sync::mpsc::channel::<String>();
        let reader_flow = flow.clone();
        // PTY reader thread with UTF-8 boundary carry buffer so multi-byte sequences never split.
        std::thread::spawn(move || {
            let mut buf = [0u8; 16_384];
            let mut carry: Vec<u8> = Vec::with_capacity(8);
            while reader_flow.wait_until_readable() {
                let n = match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                carry.extend_from_slice(&buf[..n]);
                let valid = match std::str::from_utf8(&carry) {
                    // Cut in the middle of a character, whose rest is still to come.
                    Err(error) if error.error_len().is_none() => error.valid_up_to(),
                    _ => carry.len(),
                };
                if valid > 0 {
                    let chunk = String::from_utf8_lossy(&carry[..valid]).into_owned();
                    carry.drain(..valid);
                    if chunk_tx.send(chunk).is_err() {
                        break;
                    }
                }
            }
            if !carry.is_empty() {
                let _ = chunk_tx.send(String::from_utf8_lossy(&carry).into_owned());
            }
            drop(chunk_tx);
            // Windows closes a console only once everything it still prints has been read.
            if cfg!(windows) {
                while matches!(reader.read(&mut buf), Ok(read) if read > 0) {}
            }
        });

        let (read_tx, read_rx) = std::sync::mpsc::channel::<()>();
        let manager = Arc::downgrade(&self.0);
        let printing = Arc::downgrade(&session);
        std::thread::spawn(move || {
            // Dropped once everything printed has been passed on.
            let _read = read_tx;
            while let Ok(mut data) = chunk_rx.recv() {
                while data.len() < 32_768 {
                    match chunk_rx.recv_timeout(Duration::from_millis(12)) {
                        Ok(more) => data.push_str(&more),
                        Err(_) => break,
                    }
                }
                let (Some(manager), Some(session)) = (manager.upgrade(), printing.upgrade()) else {
                    return;
                };
                Self(manager).printed(&session, data, &flow);
            }
        });

        let manager = Arc::downgrade(&self.0);
        let waiting = Arc::downgrade(&session);
        std::thread::spawn(move || {
            let status = child.wait();
            // A program left in the background can keep the terminal open for as long as it
            // runs, so the shell's own end is what counts. Windows closes the output only with
            // the terminal itself.
            if cfg!(windows) {
                if let Some(session) = waiting.upgrade() {
                    answer_cursor(&session);
                    let master = lock(&session).master.take();
                    drop(master);
                }
            }
            let _ = read_rx.recv_timeout(LAST_OUTPUT);
            if let (Some(manager), Some(session)) = (manager.upgrade(), waiting.upgrade()) {
                Self(manager).exited(&session, status.ok());
            }
        });
        if cfg!(windows) && stream_output {
            let asking = Arc::downgrade(&session);
            std::thread::spawn(move || {
                std::thread::sleep(cursor::VIEWER_ANSWERS);
                if let Some(session) = asking.upgrade() {
                    answer_cursor(&session);
                }
            });
        }
        self.watch();
        Ok(view)
    }

    fn printed(&self, session: &Session, data: String, flow: &OutputFlowControl) {
        let mut st = lock(session);
        if st.detached {
            return;
        }
        let activity = st.printed(&data).then(|| st.activity());
        if st.stream_output {
            let byte_length = data.len();
            flow.note_emitted(byte_length);
            self.send(TerminalEvent::Output {
                thread_id: st.snapshot.thread_id.clone(),
                terminal_id: st.snapshot.terminal_id.clone(),
                created_at: st.snapshot.updated_at.clone(),
                data,
                byte_length: Some(byte_length),
            });
        }
        if let Some(activity) = activity {
            self.send(activity);
        }
        drop(st);
        self.0.bell.ring();
    }

    fn exited(&self, session: &Session, status: Option<portable_pty::ExitStatus>) {
        let signal = status
            .as_ref()
            .and_then(|status| status.signal())
            .and_then(signal_name_to_number);
        let code = status
            .filter(|_| signal.is_none())
            .map(|status| status.exit_code() as i32);
        let mut st = lock(session);
        if st.detached {
            return;
        }
        // Not taken out of its lock: a write nobody reads can hold that one for good, and this
        // terminal's lock with it would stop every other terminal.
        st.writer = Writer::default();
        st.ended();
        st.snapshot.exit_code = code;
        st.snapshot.exit_signal = signal;
        self.send(TerminalEvent::Exited {
            thread_id: st.snapshot.thread_id.clone(),
            terminal_id: st.snapshot.terminal_id.clone(),
            created_at: st.snapshot.updated_at.clone(),
            exit_code: code,
            exit_signal: signal,
        });
        drop(st);
        let _changes = lock(&self.0.changes);
        self.0.save();
        self.0.forget_oldest_ended();
    }

    pub fn write(
        &self,
        thread_id: &str,
        terminal_id: &str,
        data: &str,
    ) -> Result<(), TerminalError> {
        self.write_with_options(thread_id, terminal_id, data, false)
            .map(|_| ())
    }

    /// Types into the terminal, and says what the command is that this submitted.
    pub fn write_with_options(
        &self,
        thread_id: &str,
        terminal_id: &str,
        data: &str,
        only_if_idle: bool,
    ) -> Result<Option<identity::Identity>, TerminalError> {
        let session = self.known(thread_id, terminal_id)?;
        if only_if_idle {
            check_idle(&session)?;
        }
        let (writer, identity, data) = {
            let mut st = lock(&session);
            if !st.is_running() {
                // Typed while it ended.
                return Ok(None);
            }
            let data = st.cursor.typed(data);
            if data.is_empty() {
                return Ok(None);
            }
            let data = data.as_ref();
            let identity = identity::consume_input(&mut st.typed, data);
            let before = (st.cli_kind, st.busy);
            if let Some(identity) = identity.as_ref().filter(|it| it.cli_kind != st.cli_kind) {
                st.cli_kind = identity.cli_kind;
                st.agent_seen = false;
            }
            if data.contains(['\r', '\n']) && st.cli_kind.is_some() {
                st.busy = true;
            }
            st.last_input = Some(Instant::now());
            if before != (st.cli_kind, st.busy) {
                self.send(st.activity());
            }
            (st.writer.clone(), identity, data.to_string())
        };
        self.0.bell.ring();
        // Away from the terminal's lock: a program that does not read makes this wait.
        let mut writer = lock(&writer);
        let writer = writer
            .as_mut()
            .ok_or_else(|| TerminalError::Pty("terminal stdin is closed".to_string()))?;
        writer.write_all(data.as_bytes())?;
        writer.flush()?;
        Ok(identity)
    }

    pub fn ack_output(
        &self,
        thread_id: &str,
        terminal_id: &str,
        bytes: usize,
    ) -> Result<(), TerminalError> {
        if let Some(session) = self.session(thread_id, terminal_id) {
            let flow = lock(&session).flow.clone();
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
        let session = self.known(thread_id, terminal_id)?;
        let mut st = lock(&session);
        let size = size(cols, rows);
        if let Some(master) = &st.master {
            master
                .resize(size)
                .map_err(|e| TerminalError::Pty(e.to_string()))?;
            st.snapshot.cols = size.cols;
            st.snapshot.rows = size.rows;
            st.snapshot.updated_at = now();
        }
        Ok(())
    }

    pub fn clear(&self, thread_id: &str, terminal_id: &str) -> Result<(), TerminalError> {
        if let Some(session) = self.session(thread_id, terminal_id) {
            let mut st = lock(&session);
            st.history.clear();
            st.unsaved = true;
            st.typed.clear();
            st.snapshot.updated_at = now();
            self.send(TerminalEvent::Cleared {
                thread_id: thread_id.to_string(),
                terminal_id: terminal_id.to_string(),
                created_at: st.snapshot.updated_at.clone(),
            });
            drop(st);
            self.0.bell.ring();
        }
        Ok(())
    }

    /// Starts the terminal again, in the folder and with the variables given or else its own.
    pub fn restart(
        &self,
        thread_id: &str,
        terminal_id: &str,
        cwd: Option<String>,
        cols: Option<u16>,
        rows: Option<u16>,
        env: Option<HashMap<String, String>>,
    ) -> Result<TerminalSessionSnapshot, TerminalError> {
        let _changes = lock(&self.0.changes);
        let mut opts = TerminalOpenOptions {
            thread_id: thread_id.to_string(),
            terminal_id: terminal_id.to_string(),
            cwd: ".".to_string(),
            shell: None,
            cols: default_cols(),
            rows: default_rows(),
            env: None,
            initial_command: None,
            stream_output: None,
            sign_in: None,
        };
        if let Some(session) = self.session(thread_id, terminal_id) {
            let st = lock(&session);
            if st.sign_in.is_some() {
                return Err(TerminalError::Refused(
                    "Close this authentication window and start a new sign-in attempt.",
                ));
            }
            opts.cwd = st.snapshot.cwd.clone();
            opts.shell = st.shell.clone();
            opts.cols = st.snapshot.cols;
            opts.rows = st.snapshot.rows;
            opts.env = st.env.clone();
            opts.stream_output = Some(st.stream_output);
        }
        opts.cwd = cwd.unwrap_or(opts.cwd);
        opts.cols = cols.unwrap_or(opts.cols);
        opts.rows = rows.unwrap_or(opts.rows);
        if let Some(env) = env {
            opts.env.get_or_insert_with(HashMap::new).extend(env);
        }
        self.start(opts, String::new(), true)
    }

    pub fn close(&self, thread_id: &str, terminal_id: Option<&str>) -> Result<(), TerminalError> {
        self.close_with_options(thread_id, terminal_id, false, false)
    }

    /// Closes one terminal of a thread, or all of them, and with `delete_history` forgets what
    /// they printed.
    pub fn close_with_options(
        &self,
        thread_id: &str,
        terminal_id: Option<&str>,
        only_if_idle: bool,
        delete_history: bool,
    ) -> Result<(), TerminalError> {
        let _changes = lock(&self.0.changes);
        let prefix = format!("{thread_id}\0");
        match terminal_id {
            Some(terminal_id) => {
                let session = self.session(thread_id, terminal_id);
                if let Some(session) = session.filter(|_| only_if_idle) {
                    check_idle(&session)?;
                }
                let key = Self::key(thread_id, terminal_id);
                self.0.close(|other, _| other == key);
            }
            None if only_if_idle => {
                return Err(TerminalError::Refused(
                    "An idle-only close requires a terminalId.",
                ));
            }
            None => {
                self.0.close(|key, _| key.starts_with(&prefix));
            }
        }
        if delete_history {
            self.0.delete_history(thread_id, terminal_id);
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
        let _changes = lock(&self.0.changes);
        let prefix = format!("{thread_id}\0");
        self.0
            .close(|key, st| key.starts_with(&prefix) && st.last_opened_at <= cutoff)
    }

    /// Closes everything and waits for it to end.
    pub fn close_all(&self) {
        let _changes = lock(&self.0.changes);
        self.0.save();
        let sessions = std::mem::take(&mut *lock(&self.0.sessions));
        std::thread::scope(|scope| {
            for session in sessions.values() {
                let teardown = lock(session).detach();
                scope.spawn(move || teardown.run());
            }
        });
    }

    /// The terminals without what they printed.
    pub fn list_snapshots(&self) -> Vec<TerminalSessionSnapshot> {
        let sessions: Vec<Session> = lock(&self.0.sessions).values().cloned().collect();
        sessions
            .iter()
            .map(|session| lock(session).snapshot.clone())
            .collect()
    }

    /// Whether a terminal would lose work if the server stopped.
    pub fn has_active_work(&self) -> bool {
        let sessions: Vec<Session> = lock(&self.0.sessions).values().cloned().collect();
        sessions.iter().any(|session| {
            let st = lock(session);
            st.is_running() && (st.busy || !st.stream_output)
        })
    }

    /// Starts, once, the thread that saves scrollback and looks at the processes.
    fn watch(&self) {
        self.0.watching.call_once(|| {
            let (inner, bell) = (Arc::downgrade(&self.0), self.0.bell.clone());
            std::thread::spawn(move || watch(&inner, &bell));
        });
        self.0.bell.ring();
    }
}

/// Tells the console where the cursor is, unless a viewer already did.
fn answer_cursor(session: &Session) {
    let writer = {
        let mut st = lock(session);
        if !st.cursor.answer_now() {
            return;
        }
        st.writer.clone()
    };
    cursor::answer(&writer);
}

fn watch(inner: &Weak<Inner>, bell: &Bell) {
    let mut last_look = Instant::now();
    let mut wait = Duration::ZERO;
    loop {
        if bell.wait(wait.saturating_sub(last_look.elapsed())) {
            // What follows at once is saved with it.
            std::thread::sleep(SAVE_DELAY);
            wait = wait.min(POLL);
        }
        let Some(inner) = inner.upgrade() else {
            return;
        };
        {
            let _changes = lock(&inner.changes);
            inner.save();
        }
        if last_look.elapsed() >= wait {
            wait = inner.look();
            last_look = Instant::now();
        }
    }
}

/// Fails unless the terminal is seen to run nothing. Used before something is typed into it or
/// it is closed, so not knowing is no answer.
fn check_idle(session: &Session) -> Result<(), TerminalError> {
    let pid = {
        let st = lock(session);
        let typed = st.last_input.is_some_and(|at| at.elapsed() < INPUT_SETTLES);
        if !st.is_running() {
            return Ok(());
        }
        if typed || st.agent_is_working() {
            return Err(TerminalError::Busy);
        }
        st.snapshot.pid
    };
    let seen = Snapshot::take().zip(pid);
    match seen.map(|(seen, pid)| seen.activity(pid).running) {
        Some(false) => Ok(()),
        Some(true) => Err(TerminalError::Busy),
        None => Err(TerminalError::Unverified),
    }
}

impl Inner {
    /// Looks at the processes below every terminal, and says when to look again.
    fn look(&self) -> Duration {
        let running: Vec<Session> = {
            let sessions = lock(&self.sessions);
            let running = sessions
                .values()
                .filter(|session| lock(session).is_running());
            running.cloned().collect()
        };
        if running.is_empty() {
            return Duration::from_secs(3_600);
        }
        let Some(seen) = Snapshot::take() else {
            return IDLE_POLL;
        };
        let mut busy = false;
        for session in running {
            let mut st = lock(&session);
            let Some(pid) = st.snapshot.pid else {
                continue;
            };
            if st.looked_at(seen.activity(pid)) {
                let _ = self.events.send(st.activity());
            }
            busy |= st.busy || st.agent_seems_busy();
        }
        if busy {
            POLL
        } else {
            IDLE_POLL
        }
    }

    /// Removes the terminals `chosen` names, saves what they printed and stops them.
    fn close(&self, chosen: impl Fn(&str, &SessionState) -> bool) -> usize {
        self.save();
        let mut closed = Vec::new();
        lock(&self.sessions).retain(|key, session| {
            let mut st = lock(session);
            let close = chosen(key, &st);
            if close {
                closed.push(st.detach());
            }
            !close
        });
        let count = closed.len();
        for teardown in closed {
            std::thread::spawn(move || teardown.run());
        }
        count
    }

    fn forget_oldest_ended(&self) {
        let mut sessions = lock(&self.sessions);
        let mut ended: Vec<(String, String)> = sessions
            .iter()
            .filter_map(|(key, session)| {
                let st = lock(session);
                let ended = !st.is_running() && st.sign_in.is_none();
                ended.then(|| (st.snapshot.updated_at.clone(), key.clone()))
            })
            .collect();
        ended.sort();
        for (_, key) in ended
            .iter()
            .take(ended.len().saturating_sub(MAX_ENDED_SESSIONS))
        {
            sessions.remove(key);
        }
    }

    fn file(&self, thread_id: &str, terminal_id: &str) -> Option<PathBuf> {
        let thread = encode(thread_id);
        let name = if terminal_id == DEFAULT_TERMINAL {
            format!("terminal_{thread}.log")
        } else {
            format!("terminal_{thread}_{}.log", encode(terminal_id))
        };
        Some(self.folder.as_ref()?.join(name))
    }

    /// Writes the scrollback that changed. `changes` must be held.
    fn save(&self) {
        let sessions: Vec<Session> = lock(&self.sessions).values().cloned().collect();
        for session in sessions {
            let (path, history) = {
                let mut st = lock(&session);
                if !std::mem::take(&mut st.unsaved) || st.sign_in.is_some() {
                    continue;
                }
                let Some(path) = self.file(&st.snapshot.thread_id, &st.snapshot.terminal_id) else {
                    continue;
                };
                (path, output::capped(&st.history).to_string())
            };
            let folder = path.parent().map_or(Ok(()), managed::private_dir);
            let saved = folder.and_then(|()| managed::write_private(&path, &history, false));
            if let Err(error) = saved {
                tracing::warn!(%error, "Could not save terminal history");
            }
        }
    }

    /// What a terminal printed before the server stopped.
    fn load(&self, thread_id: &str, terminal_id: &str) -> String {
        let Some(path) = self.file(thread_id, terminal_id) else {
            return String::new();
        };
        let read = std::fs::read(&path).or_else(|error| {
            // The name used before terminals had one of their own.
            let older = path.with_file_name(format!("{}.log", safe_name(thread_id)));
            if error.kind() != std::io::ErrorKind::NotFound || terminal_id != DEFAULT_TERMINAL {
                return Err(error);
            }
            std::fs::rename(&older, &path)?;
            std::fs::read(&path)
        });
        match read {
            Ok(raw) => {
                let text = output::Reader::default()
                    .read(&String::from_utf8_lossy(&raw))
                    .text;
                output::capped(&text).to_string()
            }
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(%error, "Could not read terminal history");
                }
                String::new()
            }
        }
    }

    fn delete_history(&self, thread_id: &str, terminal_id: Option<&str>) {
        let Some(folder) = &self.folder else {
            return;
        };
        let mut paths: Vec<PathBuf> = Vec::new();
        if let Some(terminal_id) = terminal_id {
            paths.extend(self.file(thread_id, terminal_id));
        } else {
            let own = format!("terminal_{}_", encode(thread_id));
            for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
                if entry.file_name().to_string_lossy().starts_with(&own) {
                    paths.push(entry.path());
                }
            }
            paths.extend(self.file(thread_id, DEFAULT_TERMINAL));
        }
        if terminal_id.map_or(true, |id| id == DEFAULT_TERMINAL) {
            paths.push(folder.join(format!("{}.log", safe_name(thread_id))));
        }
        for path in paths {
            if let Err(error) = managed::remove(&path) {
                tracing::warn!(%error, "Could not delete terminal history");
            }
        }
    }
}

fn encode(id: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(id)
}

fn safe_name(thread_id: &str) -> String {
    let keep = |c: char| c.is_ascii_alphanumeric() || ['.', '_', '-'].contains(&c);
    thread_id
        .chars()
        .map(|c| if keep(c) { c } else { '_' })
        .collect()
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
    matches!(
        key,
        "PORT" | "NO_COLOR" | "CLAUDECODE" | "ELECTRON_RUN_AS_NODE"
    )
}

/// Colours and names of the terminal the server was started from, not of the one shown here.
const DESCRIBES_ANOTHER_TERMINAL: [&str; 9] = [
    "ALACRITTY_SOCKET",
    "ALACRITTY_WINDOW_ID",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "COLORFGBG",
    "ELECTRON_RENDERER_PORT",
    "FORCE_COLOR",
    "TERM_PROGRAM_VERSION",
    "TERM_SESSION_ID",
];

/// The environment of the server, without what is only its own business.
pub fn sanitized_base_env() -> HashMap<String, String> {
    std::env::vars()
        .filter(|(k, _)| !should_strip_env_key(k) && !DESCRIBES_ANOTHER_TERMINAL.contains(&&**k))
        .collect()
}

/// Arguments and variables a shell needs to find Saint's commands and follow a GitLab sign-in.
/// Only zsh starts as a login shell, as before Rust: `/etc/profile` would rebuild the `PATH`
/// the server already read from the user's login shell.
#[cfg_attr(windows, allow(unused_variables))]
fn prepare_shell(
    shell: &str,
    cmd: &mut CommandBuilder,
    env: &mut HashMap<String, String>,
    installed: &managed::Installed,
) {
    #[cfg(not(windows))]
    {
        let mut first = String::new();
        if let Some(shim) = env.get("SAINT_GITLAB_SHIM_BIN_DIR") {
            first.push_str(&format!("{shim}:"));
        }
        if let Some(bin) = &installed.bin {
            let bin = bin.to_string_lossy().into_owned();
            first.push_str(&format!("{bin}:"));
            env.insert("SAINT_MANAGED_BIN_DIR".to_string(), bin);
        }
        let path = env.get("PATH").cloned().unwrap_or_default();
        env.insert("PATH".to_string(), first + &path);

        let name = Path::new(shell).file_name().and_then(|name| name.to_str());
        match name.unwrap_or_default().to_ascii_lowercase().as_str() {
            "zsh" => {
                cmd.args(["-l", "-o", "nopromptsp"]);
                if let Some(zsh) = &installed.zsh {
                    let zsh = zsh.to_string_lossy().into_owned();
                    if let Some(own) = env.insert("ZDOTDIR".to_string(), zsh) {
                        env.insert("SAINT_ORIGINAL_ZDOTDIR".to_string(), own);
                    }
                }
            }
            "bash" => {
                let own = env.get("PROMPT_COMMAND").cloned().unwrap_or_default();
                let hooks = managed::SHELL_HOOKS;
                let command = format!("{hooks}_saint_path; _saint_gitlab\n{own}");
                env.insert("PROMPT_COMMAND".to_string(), command);
            }
            _ => {}
        }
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
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
        let powershell = format!("{root}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe");
        if Path::new(&powershell).exists() {
            return powershell;
        }
        std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string())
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
                stream_output: Some(true),
                sign_in: None,
            })
            .expect("open pty");
        assert_eq!(snap.status, "running");
        assert!(snap.pid.is_some());

        // Nobody answers the console's question about the cursor here, as in a terminal that
        // is not on screen.
        let line = if cfg!(windows) {
            "echo \"SAINT_$(40+2)_OK\"\r"
        } else {
            "echo SAINT_$((40+2))_OK\r"
        };
        mgr.write("t-pty", "default", line).expect("write");

        let mut saw_output = false;
        let started = tokio::time::Instant::now();
        let deadline = started + Duration::from_secs(60);
        let mut collected = String::new();
        let mut arrivals = Vec::new();
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
                Ok(Ok(TerminalEvent::Output { data, .. })) => {
                    collected.push_str(&data);
                    arrivals.push((started.elapsed().as_millis(), data.len()));
                    if collected.contains("SAINT_42_OK") {
                        saw_output = true;
                        break;
                    }
                }
                Ok(Ok(_)) => {}
                Err(_) => continue,
                Ok(Err(_)) => break,
            }
        }
        assert!(
            saw_output,
            "expected PTY output, got: {collected:?}, as (ms, bytes): {arrivals:?}"
        );
        mgr.resize("t-pty", "default", 140, 40).expect("resize");
        mgr.ack_output("t-pty", "default", 128).expect("ack output");
        mgr.clear("t-pty", "default").expect("clear");
        mgr.close("t-pty", Some("default")).expect("close");
    }

    /// A console host that is left behind takes a whole processor core for good.
    #[cfg(windows)]
    #[test]
    fn a_closed_terminal_leaves_no_console_host() {
        let hosts = || {
            let below = Snapshot::take().unwrap().below(std::process::id());
            let hosts = below
                .into_iter()
                .filter(|it| it.command.contains("conhost"));
            hosts.map(|it| it.pid).collect::<Vec<_>>()
        };
        for (watched, started_for) in [(true, 0), (false, 0), (true, 1_500)] {
            let mgr = TerminalManager::new();
            let before = hosts();
            mgr.open(TerminalOpenOptions {
                thread_id: "t-host".to_string(),
                terminal_id: "default".to_string(),
                cwd: std::env::temp_dir().to_string_lossy().to_string(),
                shell: None,
                cols: 80,
                rows: 24,
                env: None,
                initial_command: None,
                stream_output: Some(watched),
                sign_in: None,
            })
            .expect("open pty");
            let opened: Vec<u32> = hosts()
                .into_iter()
                .filter(|it| !before.contains(it))
                .collect();
            assert!(!opened.is_empty(), "no console host was seen");
            std::thread::sleep(Duration::from_millis(started_for));
            mgr.close("t-host", None).expect("close");
            // Another test may have opened one of them; that one closes its own as well.
            let deadline = Instant::now() + Duration::from_secs(90);
            while hosts().iter().any(|it| opened.contains(it)) {
                assert!(Instant::now() < deadline, "watched={watched}: still there");
                std::thread::sleep(Duration::from_millis(100));
            }
        }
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
                stream_output: Some(false),
                sign_in: None,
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

    #[cfg(unix)]
    mod shells {
        use super::*;
        use std::collections::BTreeMap;
        use std::path::PathBuf;

        struct Folder(PathBuf);

        impl Drop for Folder {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        fn folder() -> Folder {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let name = format!("saint-terminal-test-{}-{n}", std::process::id());
            let folder = std::env::temp_dir().join(name);
            std::fs::create_dir_all(&folder).unwrap();
            Folder(folder)
        }

        fn options(cwd: &Path, shell: &str) -> TerminalOpenOptions {
            TerminalOpenOptions {
                thread_id: "t".into(),
                terminal_id: "default".into(),
                cwd: cwd.to_string_lossy().into_owned(),
                shell: Some(shell.into()),
                cols: 100,
                rows: 30,
                env: None,
                initial_command: None,
                stream_output: Some(true),
                sign_in: None,
            }
        }

        fn eventually(what: &str, check: impl Fn() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(15);
            while !check() {
                assert!(Instant::now() < deadline, "never happened: {what}");
                std::thread::sleep(Duration::from_millis(30));
            }
        }

        fn history(mgr: &TerminalManager) -> String {
            let session = mgr.session("t", "default").unwrap();
            let history = lock(&session).history.clone();
            history
        }

        #[test]
        fn what_was_printed_is_there_after_a_restart_until_it_is_deleted() {
            let dir = folder();
            let logs = dir.0.join("logs");
            let mgr = TerminalManager::saved_in(logs.clone());
            mgr.open(options(&dir.0, "/bin/sh")).unwrap();
            mgr.write("t", "default", "echo kept-$((40+2))\r").unwrap();
            eventually("printed", || history(&mgr).contains("kept-42"));
            mgr.close("t", None).unwrap();
            drop(mgr);

            let mgr = TerminalManager::saved_in(logs.clone());
            let opened = mgr.open(options(&dir.0, "/bin/sh")).unwrap();
            assert!(opened.history.contains("kept-42"), "{}", opened.history);
            mgr.close_with_options("t", None, false, true).unwrap();
            let left = std::fs::read_dir(&logs).unwrap().flatten();
            let left: Vec<_> = left.map(|it| it.file_name()).collect();
            assert!(
                left.iter()
                    .all(|it| !it.to_string_lossy().ends_with(".log")),
                "{left:?}"
            );
            let opened = mgr.open(options(&dir.0, "/bin/sh")).unwrap();
            assert!(!opened.history.contains("kept-42"));
            mgr.close_all();
        }

        /// A program that does not read its input makes a write wait. When the shell ends while a
        /// background program keeps the terminal open, that wait goes on.
        #[test]
        fn input_nobody_reads_does_not_keep_other_terminals_from_closing() {
            let dir = folder();
            let mgr = TerminalManager::new();
            mgr.open(options(&dir.0, "/bin/sh")).unwrap();
            let (ready, end) = (dir.0.join("ready"), dir.0.join("end"));
            let line = format!(
                "stty raw -echo; (trap '' HUP; sleep 20) & echo > {}; while ! [ -e {} ]; do sleep 0.05; done; exit\r",
                ready.display(),
                end.display()
            );
            mgr.write("t", "default", &line).unwrap();
            eventually("ready", || ready.exists());
            let writing = mgr.clone();
            std::thread::spawn(move || writing.write("t", "default", &"x".repeat(4 << 20)));
            let session = mgr.session("t", "default").unwrap();
            let writer = lock(&session).writer.clone();
            eventually("the write waits", || writer.try_lock().is_err());
            std::thread::sleep(Duration::from_millis(300));
            assert!(writer.try_lock().is_err(), "the write did not wait");

            std::fs::write(&end, "").unwrap();
            // The shell's end is noticed shortly after it.
            std::thread::sleep(LAST_OUTPUT + Duration::from_secs(1));
            let (closed, done) = std::sync::mpsc::channel();
            let closing = mgr.clone();
            std::thread::spawn(move || closed.send(closing.close("another", None).is_ok()));
            assert_eq!(done.recv_timeout(Duration::from_secs(5)), Ok(true));
            assert_eq!(lock(&session).snapshot.status, "exited");
        }

        #[test]
        fn closing_stops_what_runs_in_the_background_too() {
            let dir = folder();
            let mgr = TerminalManager::new();
            mgr.open(options(&dir.0, "/bin/bash")).unwrap();
            let pid = dir.0.join("pid");
            // Ignores the polite request, in a process group of its own. The Bash of macOS has
            // no BASHPID, so a child tells who its parent is.
            let line = format!(
                "set -m; (trap '' TERM HUP; sh -c 'echo $PPID' > {0}.new; mv {0}.new {0}; while :; do sleep 0.1; done) &\r",
                pid.display()
            );
            mgr.write("t", "default", &line).unwrap();
            eventually("started", || pid.exists());
            let pid = std::fs::read_to_string(&pid).unwrap();
            let running = || {
                std::process::Command::new("kill")
                    .args(["-0", pid.trim()])
                    .stderr(std::process::Stdio::null())
                    .status()
                    .is_ok_and(|status| status.success())
            };
            assert!(running());
            mgr.close("t", None).unwrap();
            eventually("stopped", || !running());
        }

        #[test]
        fn account_commands_run_in_every_shell_with_only_their_own_environment() {
            for shell in ["/bin/bash", "/bin/zsh"] {
                if !Path::new(shell).exists() {
                    continue;
                }
                let dir = folder();
                let mgr = TerminalManager::saved_in(dir.0.join("logs"));
                let account = |name: &str, isolated| managed::AccountCommand {
                    name: name.into(),
                    program: "/usr/bin/env".into(),
                    environment: BTreeMap::from([("ACCOUNT".into(), "it's $mine".into())]),
                    isolated,
                    withheld: Vec::new(),
                };
                mgr.set_commands(managed::Commands {
                    claude: None,
                    accounts: vec![account("codex-own", true), account("codex-shared", false)],
                });
                let mut options = options(&dir.0, shell);
                options.env = Some(HashMap::from([("OPENAI_API_KEY".into(), "other".into())]));
                mgr.open(options).unwrap();
                for name in ["codex-own", "codex-shared"] {
                    let out = dir.0.join(name);
                    let line = format!("{name} > {0}.new; mv {0}.new {0}\r", out.display());
                    mgr.write("t", "default", &line).unwrap();
                    eventually("the account command ran", || out.exists());
                    let printed = std::fs::read_to_string(&out).unwrap();
                    assert!(
                        printed.contains("ACCOUNT=it's $mine\n"),
                        "{shell}: {printed}"
                    );
                    let other = printed.contains("OPENAI_API_KEY=other");
                    assert_eq!(other, name == "codex-shared", "{shell} {name}");
                }
                mgr.close_all();
            }
        }

        #[test]
        fn a_sign_in_terminal_stays_with_its_account() {
            let dir = folder();
            let mgr = TerminalManager::new();
            let sign_in = |account: &str| TerminalOpenOptions {
                sign_in: Some(SignIn {
                    account: account.into(),
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), "echo as-$WHO; sleep 30".into()],
                    environment: HashMap::from([("WHO".into(), account.into())]),
                }),
                ..options(&dir.0, "/bin/sh")
            };
            let first = mgr.open(sign_in("one")).unwrap();
            eventually("ran", || history(&mgr).contains("as-one"));
            // Showing it again does not start a second sign-in.
            assert_eq!(mgr.open(sign_in("one")).unwrap().pid, first.pid);
            assert!(matches!(
                mgr.open(sign_in("two")),
                Err(TerminalError::Refused(_))
            ));
            let again = mgr.restart("t", "default", None, None, None, None);
            assert!(matches!(again, Err(TerminalError::Refused(_))));
            mgr.close_all();
        }

        #[test]
        fn a_running_command_is_work_and_an_agent_is_named() {
            let dir = folder();
            let mgr = TerminalManager::new();
            mgr.open(options(&dir.0, "/bin/sh")).unwrap();
            assert!(!mgr.has_active_work());
            let started = dir.0.join("started");
            let line = format!("echo > {}; sleep 30\r", started.display());
            mgr.write("t", "default", &line).unwrap();
            eventually("started", || started.exists());
            eventually("busy", || mgr.has_active_work());
            let refused = mgr.write_with_options("t", "default", "x", true);
            assert!(matches!(refused, Err(TerminalError::Busy)));
            let missing = mgr.write("t", "other", "x").unwrap_err().to_string();
            assert_eq!(missing, "Terminal is not running for thread: t, terminal: other");
            mgr.close_all();

            let mut events = mgr.subscribe();
            mgr.open(options(&dir.0, "/bin/sh")).unwrap();
            let named = mgr.write_with_options("t", "default", "codex --help\r", false);
            let named = named.unwrap().unwrap();
            assert_eq!(named.cli_kind, Some(identity::CliKind::Codex));
            let mut seen = Vec::new();
            while let Ok(event) = events.try_recv() {
                seen.push(serde_json::to_value(event).unwrap());
            }
            let codex =
                |it: &serde_json::Value| it["type"] == "activity" && it["cliKind"] == "codex";
            assert!(seen.iter().any(codex), "{seen:?}");
            mgr.close_all();
        }
    }
}
