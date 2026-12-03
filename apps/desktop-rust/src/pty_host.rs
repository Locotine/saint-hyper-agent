// FILE: pty_host.rs
// Purpose: Native Rust PTY host using `portable-pty`.
//          Replaces `node-pty` so the sidecar server needs zero C++ addons.
//          Exposes a local authenticated loopback TCP bridge
//          (`SAINT_RUST_PTY_PORT` / `SAINT_RUST_PTY_TOKEN`) for `apps/server`.
// Layer: Native Terminal / PTY subsystem (Option 1A+ / 4A).

use base64::Engine as _;
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use uuid::Uuid;

const WINDOWS_VERBATIM_CMD_ENV: &str = "SAINT_PTY_VERBATIM_CMD";

fn is_windows_cmd_shell(shell: &str) -> bool {
    let trimmed = shell.trim().trim_matches('"');
    let file_name = trimmed
        .rsplit(|c| c == '\\' || c == '/')
        .next()
        .unwrap_or(trimmed);
    file_name.eq_ignore_ascii_case("cmd") || file_name.eq_ignore_ascii_case("cmd.exe")
}

/// `portable-pty`'s Windows `CommandBuilder::cmdline()` unconditionally runs MSVCRT `append_quoted`
/// on every argument containing spaces or quotes, turning `call "C:\..."` into `"call \"C:\...\""`
/// which `cmd.exe /s /c` rejects. Passing the verbatim `/c` command line through an unquoted
/// `%SAINT_PTY_VERBATIM_CMD%` argument bypasses `append_quoted` (zero spaces/quotes) while letting
/// `cmd.exe` expand and execute the exact batch command line verbatim and immediately clear the var.
fn resolve_windows_verbatim_cmd_args(
    shell: &str,
    args: &[String],
    windows_verbatim_arguments: bool,
) -> (Vec<String>, Option<(&'static str, String)>) {
    if !windows_verbatim_arguments || !is_windows_cmd_shell(shell) {
        return (args.to_vec(), None);
    }
    let Some(c_pos) = args.iter().position(|arg| arg.eq_ignore_ascii_case("/c")) else {
        return (args.to_vec(), None);
    };
    if c_pos + 1 >= args.len() {
        return (args.to_vec(), None);
    }
    let raw_command_line = args[c_pos + 1..].join(" ");
    let mut rewritten = args[..=c_pos].to_vec();
    rewritten.push(format!("%{WINDOWS_VERBATIM_CMD_ENV}%"));
    (
        rewritten,
        Some((
            WINDOWS_VERBATIM_CMD_ENV,
            format!("set {WINDOWS_VERBATIM_CMD_ENV}=& {raw_command_line}"),
        )),
    )
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum BridgeClientCommand {
    #[serde(rename_all = "camelCase")]
    Spawn {
        token: String,
        shell: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        windows_verbatim_arguments: bool,
        cwd: String,
        cols: u16,
        rows: u16,
        #[serde(default)]
        env: HashMap<String, String>,
    },
    #[serde(rename_all = "camelCase")]
    Write { data_base64: String },
    #[serde(rename_all = "camelCase")]
    Resize { cols: u16, rows: u16 },
    #[serde(rename_all = "camelCase")]
    Kill,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum BridgeServerEvent<'a> {
    #[serde(rename_all = "camelCase")]
    Spawned { pid: u32 },
    #[serde(rename_all = "camelCase")]
    Data { data_base64: &'a str },
    #[serde(rename_all = "camelCase")]
    Exit {
        exit_code: i32,
        signal: Option<i32>,
    },
    #[serde(rename_all = "camelCase")]
    Error { message: String },
}

fn send_bridge_event_with_buf(
    writer: &Arc<Mutex<TcpStream>>,
    event: &BridgeServerEvent<'_>,
    buf: &mut Vec<u8>,
) -> bool {
    buf.clear();
    if serde_json::to_writer(&mut *buf, event).is_err() {
        return false;
    }
    buf.push(b'\n');
    let Ok(mut guard) = writer.lock() else {
        return false;
    };
    guard.write_all(buf).and_then(|_| guard.flush()).is_ok()
}

fn send_bridge_event(writer: &Arc<Mutex<TcpStream>>, event: &BridgeServerEvent<'_>) -> bool {
    let mut buf = Vec::with_capacity(128);
    send_bridge_event_with_buf(writer, event, &mut buf)
}

fn send_exit_or_shutdown_bridge_stream(
    writer: &Arc<Mutex<TcpStream>>,
    shutdown_stream: Option<&TcpStream>,
    exit_code: i32,
    deadline: std::time::Instant,
) -> bool {
    loop {
        match writer.try_lock() {
            Ok(mut guard) => {
                let _ = guard.set_write_timeout(Some(Duration::from_millis(250)));
                let mut frame = Vec::with_capacity(64);
                let sent = serde_json::to_writer(
                    &mut frame,
                    &BridgeServerEvent::Exit {
                        exit_code,
                        signal: None,
                    },
                )
                .is_ok()
                    && {
                        frame.push(b'\n');
                        guard
                            .write_all(&frame)
                            .and_then(|_| guard.flush())
                            .is_ok()
                    };
                let _ = guard.shutdown(std::net::Shutdown::Both);
                return sent;
            }
            Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                let guard = poisoned.into_inner();
                let _ = guard.shutdown(std::net::Shutdown::Both);
                return false;
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= deadline {
                    if let Some(stream) = shutdown_stream {
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                    }
                    return false;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    let n = reader.by_ref().take((max_bytes + 1) as u64).read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > max_bytes && !buf.ends_with(b"\n") {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Bridge frame exceeded maximum line size",
        ));
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

struct ActivePtySession {
    pid: u32,
    exited: Arc<AtomicBool>,
    killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
    shutdown_stream: Option<TcpStream>,
}

fn handle_pty_bridge_client(
    stream: TcpStream,
    expected_token: String,
    active_sessions: Arc<Mutex<HashMap<u64, ActivePtySession>>>,
    next_session_id: Arc<AtomicU64>,
) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let Ok(writer_stream) = stream.try_clone() else {
        return;
    };
    let shutdown_stream = stream.try_clone().ok();
    let shutdown_stream_for_registry = stream.try_clone().ok();
    let writer = Arc::new(Mutex::new(writer_stream));
    let mut reader = BufReader::new(stream);

    let Ok(Some(first_line)) = read_bounded_line(&mut reader, 64 * 1024) else {
        return;
    };
    let _ = reader.get_ref().set_read_timeout(None);
    let Ok(BridgeClientCommand::Spawn {
        token,
        shell,
        args,
        windows_verbatim_arguments,
        cwd,
        cols,
        rows,
        env,
    }) = serde_json::from_str::<BridgeClientCommand>(&first_line)
    else {
        let _ = send_bridge_event(
            &writer,
            &BridgeServerEvent::Error {
                message: "Expected initial spawn command".into(),
            },
        );
        return;
    };

    if !constant_time_eq(token.as_bytes(), expected_token.as_bytes()) {
        let _ = send_bridge_event(
            &writer,
            &BridgeServerEvent::Error {
                message: "Invalid PTY bridge token".into(),
            },
        );
        return;
    }

    let pty_system = native_pty_system();
    let size = PtySize {
        rows: rows.max(2),
        cols: cols.max(8),
        pixel_width: 0,
        pixel_height: 0,
    };
    let pair = match pty_system.openpty(size) {
        Ok(p) => p,
        Err(e) => {
            let _ = send_bridge_event(
                &writer,
                &BridgeServerEvent::Error {
                    message: format!("Failed to open native PTY: {e}"),
                },
            );
            return;
        }
    };

    let (effective_args, verbatim_env) = if cfg!(windows) {
        resolve_windows_verbatim_cmd_args(&shell, &args, windows_verbatim_arguments)
    } else {
        (args, None)
    };
    let mut cmd = CommandBuilder::new(&shell);
    for arg in &effective_args {
        cmd.arg(arg);
    }
    cmd.cwd(&cwd);
    // The server sends the complete, already-sanitized terminal env; inheriting
    // the desktop process env would bring back keys it deliberately removed.
    cmd.env_clear();
    for (k, v) in &env {
        cmd.env(k, v);
    }
    if let Some((key, value)) = verbatim_env {
        cmd.env(key, value);
    }

    let mut child = match pair.slave.spawn_command(cmd) {
        Ok(c) => c,
        Err(e) => {
            let _ = send_bridge_event(
                &writer,
                &BridgeServerEvent::Error {
                    message: format!("Failed to spawn PTY process '{shell}': {e}"),
                },
            );
            return;
        }
    };
    drop(pair.slave);

    let pid = child.process_id().unwrap_or(0);
    let mut pty_reader = match pair.master.try_clone_reader() {
        Ok(r) => r,
        Err(e) => {
            let _ = send_bridge_event(
                &writer,
                &BridgeServerEvent::Error {
                    message: format!("Failed to clone PTY reader: {e}"),
                },
            );
            return;
        }
    };
    let pty_writer = match pair.master.take_writer() {
        Ok(w) => w,
        Err(e) => {
            let _ = send_bridge_event(
                &writer,
                &BridgeServerEvent::Error {
                    message: format!("Failed to take PTY writer: {e}"),
                },
            );
            return;
        }
    };
    let master = Arc::new(Mutex::new(Some(pair.master)));
    let pty_writer = Arc::new(Mutex::new(Some(pty_writer)));
    let exited = Arc::new(AtomicBool::new(false));
    let mut child_killer = child.clone_killer();
    let session_id = next_session_id.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut guard) = active_sessions.lock() {
        guard.insert(
            session_id,
            ActivePtySession {
                pid,
                exited: Arc::clone(&exited),
                killer: child.clone_killer(),
                shutdown_stream: shutdown_stream_for_registry,
            },
        );
    }

    if !send_bridge_event(&writer, &BridgeServerEvent::Spawned { pid }) {
        if let Ok(mut guard) = active_sessions.lock() {
            guard.remove(&session_id);
        }
        let _ = child_killer.kill();
        return;
    }

    let reader_done_pair = Arc::new((Mutex::new(false), Condvar::new()));

    fn take_and_drop<T>(slot: &Mutex<Option<T>>) {
        let taken = slot.lock().ok().and_then(|mut guard| guard.take());
        drop(taken);
    }

    let writer_for_output = Arc::clone(&writer);
    let reader_done_for_output = Arc::clone(&reader_done_pair);
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        let mut encoded_buf = String::with_capacity(11 * 1024);
        let mut frame_buf = Vec::with_capacity(12 * 1024);
        #[cfg(windows)]
        let mut send_open = true;
        while let Ok(n) = pty_reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            #[cfg(windows)]
            if !send_open {
                continue;
            }
            encoded_buf.clear();
            base64::engine::general_purpose::STANDARD.encode_string(&buf[..n], &mut encoded_buf);
            if !send_bridge_event_with_buf(
                &writer_for_output,
                &BridgeServerEvent::Data {
                    data_base64: &encoded_buf,
                },
                &mut frame_buf,
            ) {
                #[cfg(windows)]
                {
                    // Client disconnected: keep draining (discarding) output until EOF
                    // so ConPTY's pipe never backs up and blocks ClosePseudoConsole.
                    send_open = false;
                }
                #[cfg(not(windows))]
                {
                    break;
                }
            }
        }

        let (done_lock, done_cvar) = &*reader_done_for_output;
        if let Ok(mut done) = done_lock.lock() {
            *done = true;
            done_cvar.notify_all();
        }
    });

    let writer_for_wait = Arc::clone(&writer);
    let reader_done_for_wait = Arc::clone(&reader_done_pair);
    let master_for_wait = Arc::clone(&master);
    let pty_writer_for_wait = Arc::clone(&pty_writer);
    let exited_for_wait = Arc::clone(&exited);
    std::thread::spawn(move || {
        let exit_code = child
            .wait()
            .map(|status| status.exit_code() as i32)
            .unwrap_or(1);
        exited_for_wait.store(true, Ordering::SeqCst);

        // Drop the writer and ConPTY master on a short-lived thread outside their mutex locks
        // so ClosePseudoConsole flushes remaining output without blocking the 2s drain timer
        // if pty_reader is backpressured.
        std::thread::spawn(move || {
            take_and_drop(&pty_writer_for_wait);
            take_and_drop(&master_for_wait);
        });

        // Wait (up to 2s) for pty_reader to finish forwarding trailing Data frames.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let (done_lock, done_cvar) = &*reader_done_for_wait;
        if let Ok(mut guard) = done_lock.lock() {
            while !*guard {
                let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now())
                else {
                    break;
                };
                match done_cvar.wait_timeout(guard, remaining) {
                    Ok((next_guard, timeout_res)) => {
                        guard = next_guard;
                        if timeout_res.timed_out() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        }

        let lock_deadline = deadline.max(std::time::Instant::now() + Duration::from_millis(100));
        let _ = send_exit_or_shutdown_bridge_stream(
            &writer_for_wait,
            shutdown_stream.as_ref(),
            exit_code,
            lock_deadline,
        );
    });

    while let Ok(Some(line)) = read_bounded_line(&mut reader, 2 * 1024 * 1024) {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(command) = serde_json::from_str::<BridgeClientCommand>(&line) else {
            continue;
        };
        match command {
            BridgeClientCommand::Write { data_base64 } => {
                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&data_base64) {
                    if let Ok(mut guard) = pty_writer.lock() {
                        if let Some(w) = guard.as_mut() {
                            let _ = w.write_all(&bytes).and_then(|_| w.flush());
                        }
                    }
                }
            }
            BridgeClientCommand::Resize { cols, rows } => {
                if let Ok(guard) = master.lock() {
                    if let Some(m) = guard.as_ref() {
                        let _ = m.resize(PtySize {
                            rows: rows.max(2),
                            cols: cols.max(8),
                            pixel_width: 0,
                            pixel_height: 0,
                        });
                    }
                }
            }
            BridgeClientCommand::Kill => {
                break;
            }
            BridgeClientCommand::Spawn { .. } => {}
        }
    }

    let removed = active_sessions
        .lock()
        .ok()
        .and_then(|mut guard| guard.remove(&session_id));
    if let Some(session) = removed {
        if !session.exited.load(Ordering::SeqCst) {
            if pid > 0 {
                crate::backend::BackendSupervisor::kill_process_tree_no_reap(pid);
            }
            let _ = child_killer.kill();
        }
    }
    std::thread::spawn(move || {
        take_and_drop(&pty_writer);
        take_and_drop(&master);
    });
}

pub struct PtyHostManager {
    bridge_port: u16,
    bridge_token: String,
    active_sessions: Arc<Mutex<HashMap<u64, ActivePtySession>>>,
}

impl PtyHostManager {
    pub fn new() -> Self {
        let bridge_token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let active_sessions = Arc::new(Mutex::new(HashMap::new()));
        let next_session_id = Arc::new(AtomicU64::new(1));
        let listener = TcpListener::bind("127.0.0.1:0").ok();
        let bridge_port = listener
            .as_ref()
            .and_then(|l| l.local_addr().ok())
            .map(|a| a.port())
            .unwrap_or(0);

        if let Some(listener) = listener {
            let token_for_server = bridge_token.clone();
            let sessions_for_server = Arc::clone(&active_sessions);
            let next_id_for_server = Arc::clone(&next_session_id);
            std::thread::spawn(move || {
                for incoming in listener.incoming().flatten() {
                    let token = token_for_server.clone();
                    let sessions = Arc::clone(&sessions_for_server);
                    let next_id = Arc::clone(&next_id_for_server);
                    std::thread::spawn(move || {
                        handle_pty_bridge_client(incoming, token, sessions, next_id);
                    });
                }
            });
        }

        Self {
            bridge_port,
            bridge_token,
            active_sessions,
        }
    }

    pub fn bridge_port(&self) -> u16 {
        self.bridge_port
    }

    pub fn bridge_token(&self) -> &str {
        &self.bridge_token
    }

    /// Synchronously terminates every active PTY process tree before app exit or `app.restart()`.
    /// Signals live non-exited sessions in parallel and shares a single grace wait on Unix so
    /// teardown latency stays bounded even with many open terminals.
    pub fn kill_all_sync(&self) {
        let drained: Vec<ActivePtySession> = self
            .active_sessions
            .lock()
            .map(|mut guard| guard.drain().map(|(_, session)| session).collect())
            .unwrap_or_default();

        let mut live_sessions = Vec::with_capacity(drained.len());
        for mut session in drained {
            if let Some(stream) = session.shutdown_stream.take() {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
            if !session.exited.load(Ordering::SeqCst) {
                live_sessions.push(session);
            }
        }
        if live_sessions.is_empty() {
            return;
        }

        #[cfg(unix)]
        {
            let mut pending: Vec<(libc::pid_t, Arc<AtomicBool>)> =
                Vec::with_capacity(live_sessions.len());
            for session in &live_sessions {
                if session.exited.load(Ordering::SeqCst) {
                    continue;
                }
                let Ok(pgid) = libc::pid_t::try_from(session.pid) else {
                    continue;
                };
                if pgid <= 0 {
                    continue;
                }
                // SAFETY: signals the PTY process group without calling `waitpid`
                // (preserving the waiter thread's sole reaping ownership).
                let term_rc = unsafe { libc::killpg(pgid, libc::SIGTERM) };
                if term_rc == 0
                    || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
                {
                    pending.push((pgid, Arc::clone(&session.exited)));
                }
            }

            if !pending.is_empty() {
                let deadline = std::time::Instant::now() + Duration::from_millis(250);
                while !pending.is_empty() && std::time::Instant::now() < deadline {
                    pending.retain(|(pgid, exited)| {
                        if exited.load(Ordering::SeqCst) {
                            return false;
                        }
                        // SAFETY: signal 0 probes process-group existence without reaping.
                        let probe_rc = unsafe { libc::killpg(*pgid, 0) };
                        probe_rc == 0
                            || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
                    });
                    if pending.is_empty() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                for (pgid, exited) in pending {
                    if !exited.load(Ordering::SeqCst) {
                        // SAFETY: escalate remaining live process groups after shared grace window.
                        unsafe {
                            let _ = libc::killpg(pgid, libc::SIGKILL);
                        }
                    }
                }
            }

            for mut session in live_sessions {
                if !session.exited.load(Ordering::SeqCst) {
                    let _ = session.killer.kill();
                }
            }
        }

        #[cfg(target_os = "windows")]
        {
            let handles: Vec<std::thread::JoinHandle<()>> = live_sessions
                .into_iter()
                .map(|mut session| {
                    std::thread::spawn(move || {
                        if session.exited.load(Ordering::SeqCst) {
                            return;
                        }
                        if session.pid > 0 {
                            crate::backend::BackendSupervisor::kill_process_tree_no_reap(
                                session.pid,
                            );
                        }
                        if !session.exited.load(Ordering::SeqCst) {
                            let _ = session.killer.kill();
                        }
                    })
                })
                .collect();
            for handle in handles {
                let _ = handle.join();
            }
        }

        #[cfg(not(any(unix, target_os = "windows")))]
        {
            for mut session in live_sessions {
                if !session.exited.load(Ordering::SeqCst) {
                    let _ = session.killer.kill();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_reports_exit_when_process_terminates_while_client_stays_connected() {
        let manager = PtyHostManager::new();
        let port = manager.bridge_port();
        assert!(port > 0, "bridge port should be bound");

        let stream = TcpStream::connect(("127.0.0.1", port)).expect("connect to PTY bridge");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut writer = stream.try_clone().unwrap();
        let reader = BufReader::new(stream);

        #[cfg(target_os = "windows")]
        let (shell, args, env) = {
            let comspec = std::env::var("COMSPEC")
                .unwrap_or_else(|_| "C:\\Windows\\System32\\cmd.exe".to_string());
            let mut env_map = HashMap::new();
            if let Ok(sys_root) = std::env::var("SystemRoot") {
                env_map.insert("SystemRoot".to_string(), sys_root);
            }
            (
                comspec,
                vec![
                    "/C".to_string(),
                    "echo pty-exit-ok & exit /b 7".to_string(),
                ],
                env_map,
            )
        };
        #[cfg(not(target_os = "windows"))]
        let (shell, args, env) = (
            "/bin/sh".to_string(),
            vec![
                "-c".to_string(),
                "echo pty-exit-ok; exit 7".to_string(),
            ],
            HashMap::<String, String>::new(),
        );

        let spawn_cmd = serde_json::json!({
            "type": "spawn",
            "token": manager.bridge_token(),
            "shell": shell,
            "args": args,
            "cwd": std::env::temp_dir().to_string_lossy(),
            "cols": 80,
            "rows": 24,
            "env": env,
        });
        writer
            .write_all(format!("{spawn_cmd}\n").as_bytes())
            .unwrap();
        writer.flush().unwrap();

        let mut saw_spawned = false;
        let mut exit_events = 0;
        let mut reported_exit_code = None::<i64>;
        let mut decoded_output = String::new();

        for line_res in reader.lines() {
            let Ok(line) = line_res else {
                break;
            };
            if line.trim().is_empty() {
                continue;
            }
            let val: serde_json::Value = serde_json::from_str(&line).unwrap();
            match val.get("type").and_then(|v| v.as_str()) {
                Some("spawned") => {
                    saw_spawned = true;
                }
                Some("data") => {
                    if let Some(b64) = val.get("dataBase64").and_then(|v| v.as_str()) {
                        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                            let chunk = String::from_utf8_lossy(&bytes);
                            if chunk.contains("\x1b[6n") {
                                let dsr_reply = serde_json::json!({
                                    "type": "write",
                                    "dataBase64": base64::engine::general_purpose::STANDARD.encode("\x1b[1;1R"),
                                });
                                let _ = writer
                                    .write_all(format!("{dsr_reply}\n").as_bytes())
                                    .and_then(|_| writer.flush());
                            }
                            decoded_output.push_str(&chunk);
                        }
                    }
                }
                Some("exit") => {
                    exit_events += 1;
                    reported_exit_code = val.get("exitCode").and_then(|v| v.as_i64());
                    break;
                }
                _ => {}
            }
        }

        assert!(saw_spawned, "must receive spawned event");
        assert!(
            decoded_output.contains("pty-exit-ok"),
            "must flush output before exit, got: {decoded_output:?}"
        );
        assert_eq!(exit_events, 1, "must receive exit event exactly once");
        assert_eq!(
            reported_exit_code,
            Some(7),
            "must report the real non-zero exit code from child.wait()"
        );
    }

    #[test]
    fn send_exit_or_shutdown_shuts_down_cloned_stream_when_writer_mutex_is_held_by_blocked_reader()
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let (server_stream, _) = listener.accept().unwrap();
        let shutdown_handle = server_stream.try_clone().unwrap();
        let writer = Arc::new(Mutex::new(server_stream));

        // Simulate pty_reader holding the writer mutex while blocked on a backpressured socket.
        let held_guard = writer.lock().unwrap();
        let start = std::time::Instant::now();
        let sent = send_exit_or_shutdown_bridge_stream(
            &writer,
            Some(&shutdown_handle),
            0,
            std::time::Instant::now() + Duration::from_millis(80),
        );
        assert!(
            !sent,
            "must not claim Exit was sent when writer lock is contended past deadline"
        );
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "must bound try_lock wait to deadline instead of blocking on mutex"
        );

        // Client must observe EOF immediately because shutdown_handle shut down the socket.
        let mut client_reader = client;
        let mut buf = [0u8; 16];
        let read_res = client_reader.read(&mut buf);
        assert!(
            matches!(read_res, Ok(0) | Err(_)),
            "client must observe socket shutdown even while writer mutex remains held, got: {read_res:?}"
        );
        drop(held_guard);
    }

    #[test]
    fn rewrites_windows_verbatim_cmd_args_via_unquoted_env_var() {
        let args: Vec<String> = vec![
            "/d".into(),
            "/s".into(),
            "/v:off".into(),
            "/c".into(),
            r#"call "C:\Program Files\Saint CLI\codex.cmd" login --device"#.into(),
        ];
        let (rewritten, env_entry) =
            resolve_windows_verbatim_cmd_args(r"C:\Windows\System32\cmd.exe", &args, true);
        assert_eq!(
            rewritten,
            vec![
                "/d",
                "/s",
                "/v:off",
                "/c",
                "%SAINT_PTY_VERBATIM_CMD%",
            ]
        );
        assert!(rewritten
            .iter()
            .all(|arg| !arg.contains(' ') && !arg.contains('"')));
        assert_eq!(
            env_entry,
            Some((
                WINDOWS_VERBATIM_CMD_ENV,
                r#"set SAINT_PTY_VERBATIM_CMD=& call "C:\Program Files\Saint CLI\codex.cmd" login --device"#
                    .to_string()
            ))
        );

        let (untouched, no_env) =
            resolve_windows_verbatim_cmd_args(r"C:\Windows\System32\cmd.exe", &args, false);
        assert_eq!(untouched, args);
        assert_eq!(no_env, None);

        let (non_cmd, non_cmd_env) = resolve_windows_verbatim_cmd_args("/bin/bash", &args, true);
        assert_eq!(non_cmd, args);
        assert_eq!(non_cmd_env, None);
    }

    #[test]
    fn send_bridge_event_with_buf_reuses_buffer_and_emits_ndjson() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let (server_stream, _) = listener.accept().unwrap();
        let writer = Arc::new(Mutex::new(server_stream));
        let mut frame_buf = Vec::with_capacity(256);

        assert!(send_bridge_event_with_buf(
            &writer,
            &BridgeServerEvent::Data {
                data_base64: "aGVsbG8=",
            },
            &mut frame_buf,
        ));
        assert!(send_bridge_event_with_buf(
            &writer,
            &BridgeServerEvent::Data {
                data_base64: "d29ybGQ=",
            },
            &mut frame_buf,
        ));
        drop(writer);

        let lines: Vec<String> = BufReader::new(client)
            .lines()
            .map(|l| l.unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        let first: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        let second: serde_json::Value = serde_json::from_str(&lines[1]).unwrap();
        assert_eq!(first, serde_json::json!({ "type": "data", "dataBase64": "aGVsbG8=" }));
        assert_eq!(second, serde_json::json!({ "type": "data", "dataBase64": "d29ybGQ=" }));
    }

    #[cfg(unix)]
    #[test]
    fn kill_all_sync_shares_single_grace_wait_across_multiple_ptys() {
        let manager = PtyHostManager::new();
        let port = manager.bridge_port();
        let mut streams = Vec::new();
        for _ in 0..4 {
            let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            let spawn_cmd = serde_json::json!({
                "type": "spawn",
                "token": manager.bridge_token(),
                "shell": "/bin/sh",
                "args": ["-c", "trap '' TERM; sleep 30"],
                "cwd": std::env::temp_dir().to_string_lossy(),
                "cols": 80,
                "rows": 24,
                "env": {},
            });
            writer
                .write_all(format!("{spawn_cmd}\n").as_bytes())
                .unwrap();
            writer.flush().unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.contains("\"spawned\""), "expected spawned event: {line}");
            streams.push((writer, reader));
        }

        // Wait briefly for shells to install the TERM trap so all 4 hit the grace wait.
        std::thread::sleep(Duration::from_millis(80));
        let start = std::time::Instant::now();
        manager.kill_all_sync();
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_millis(850),
            "4 SIGTERM-ignoring PTYs should share one ~250ms grace wait instead of 4x250ms serial, took {elapsed:?}"
        );
        drop(streams);
    }
}
