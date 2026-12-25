// FILE: remote_ssh_askpass.rs
// Purpose: Cross-platform SSH_ASKPASS loopback coordinator and passphrase persistence
//          for encrypted SSH private keys in Remote SSH.
// Layer: Desktop Remote SSH subsystem.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub const ASKPASS_PORT_ENV: &str = "SAINT_SSH_ASKPASS_PORT";
pub const ASKPASS_TOKEN_ENV: &str = "SAINT_SSH_ASKPASS_TOKEN";
pub const PASSPHRASES_FILE_NAME: &str = "remote-ssh-passphrases.json";
/// How long a prompt stays on screen without an answer.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(180);
/// How often a waiting prompt checks whether it is on screen now.
const PROMPT_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// The coordinator always answers, but only after the prompts of other hosts before this one.
const HELPER_READ_TIMEOUT: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopRemoteSshPassphrasePrompt {
    pub request_id: String,
    pub host: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopRemoteSshPassphraseSubmission {
    pub request_id: String,
    #[serde(default)]
    pub passphrase: Option<String>,
    #[serde(default)]
    pub remember: bool,
    #[serde(default)]
    pub canceled: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedPassphrasesEnvelope {
    version: u32,
    passphrases: HashMap<String, String>,
}

#[derive(Debug, Clone)]
enum PassphraseReply {
    Submit { passphrase: String, remember: bool },
    Cancel,
}

struct PendingPassphraseRequest {
    prompt: DesktopRemoteSshPassphrasePrompt,
    tx: mpsc::Sender<PassphraseReply>,
}

/// Runs as an `SSH_ASKPASS` helper when OpenSSH invokes `saint-desktop` with
/// `SAINT_SSH_ASKPASS_PORT` and `SAINT_SSH_ASKPASS_TOKEN` set.
/// Returns `true` if helper mode was handled (caller should exit immediately).
pub fn maybe_run_askpass_helper() -> Option<i32> {
    let port_raw = std::env::var(ASKPASS_PORT_ENV).ok()?;
    let token = std::env::var(ASKPASS_TOKEN_ENV).ok()?;
    let port: u16 = port_raw.trim().parse().ok()?;
    if token.trim().is_empty() {
        return Some(1);
    }
    let prompt_arg = std::env::args().nth(1).unwrap_or_default();
    match request_passphrase_from_coordinator(port, token.trim(), &prompt_arg) {
        Ok(Some(passphrase)) => {
            let mut stdout = std::io::stdout().lock();
            if stdout.write_all(passphrase.as_bytes()).is_ok()
                && stdout.write_all(b"\n").is_ok()
                && stdout.flush().is_ok()
            {
                Some(0)
            } else {
                Some(1)
            }
        }
        _ => Some(1),
    }
}

pub(crate) fn request_passphrase_from_coordinator(
    port: u16,
    token: &str,
    prompt: &str,
) -> std::io::Result<Option<String>> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    let _ = stream.set_read_timeout(Some(HELPER_READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let sanitized_prompt = prompt.replace(['\r', '\n'], " ");
    write!(stream, "{token}\n{sanitized_prompt}\n")?;
    stream.flush()?;
    let _ = stream.shutdown(Shutdown::Write);

    let mut reader = BufReader::new(stream);
    let mut status = String::new();
    reader.read_line(&mut status)?;
    if status.trim() != "OK" {
        return Ok(None);
    }
    let mut passphrase = String::new();
    reader.read_to_string(&mut passphrase)?;
    Ok(Some(passphrase))
}

/// Ends the answer before the socket closes. Windows can reset a connection that is just closed,
/// and the helper then loses the passphrase it was sent.
fn close_after_answer(mut stream: TcpStream) {
    let _ = stream.shutdown(Shutdown::Write);
    let _ = std::io::copy(&mut stream, &mut std::io::sink());
}

pub(crate) fn is_passphrase_prompt(prompt: &str) -> bool {
    let lower = prompt.to_ascii_lowercase();
    lower.contains("passphrase") || lower.contains("pin for")
}

pub struct SshPassphraseCoordinator {
    store_path: PathBuf,
    remembered: Mutex<HashMap<String, String>>,
    session_cache: Mutex<HashMap<String, String>>,
    /// The first one is on screen; the others follow in turn.
    pending: Mutex<VecDeque<PendingPassphraseRequest>>,
    prompt_timeout: Duration,
}

impl SshPassphraseCoordinator {
    pub fn new(state_dir: &Path) -> Self {
        let store_path = state_dir.join(PASSPHRASES_FILE_NAME);
        let remembered = Self::load_remembered(&store_path);
        Self {
            store_path,
            remembered: Mutex::new(remembered),
            session_cache: Mutex::new(HashMap::new()),
            pending: Mutex::new(VecDeque::new()),
            prompt_timeout: PROMPT_TIMEOUT,
        }
    }

    fn load_remembered(path: &Path) -> HashMap<String, String> {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return HashMap::new();
        };
        let Ok(env) = serde_json::from_str::<PersistedPassphrasesEnvelope>(&raw) else {
            return HashMap::new();
        };
        env.passphrases
    }

    fn save_remembered(&self, map: &HashMap<String, String>) {
        if let Some(parent) = self.store_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let env = PersistedPassphrasesEnvelope {
            version: 1,
            passphrases: map.clone(),
        };
        let Ok(json) = serde_json::to_string_pretty(&env) else {
            return;
        };
        let tmp = self.store_path.with_extension("json.tmp");
        if std::fs::write(&tmp, json.as_bytes()).is_err() {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        let _ = std::fs::rename(&tmp, &self.store_path);
    }

    pub fn pending_prompt(&self) -> Option<DesktopRemoteSshPassphrasePrompt> {
        self.pending
            .lock()
            .ok()
            .and_then(|queue| queue.front().map(|req| req.prompt.clone()))
    }

    /// Also true while the prompt waits behind one of another host: `ssh` waits either way.
    pub fn has_pending_prompt_for(&self, host: &str) -> bool {
        self.pending
            .lock()
            .ok()
            .is_some_and(|queue| queue.iter().any(|req| req.prompt.host == host))
    }

    pub fn has_remembered_passphrase(&self, host: &str) -> bool {
        self.remembered
            .lock()
            .ok()
            .is_some_and(|rem| rem.contains_key(host))
    }

    pub fn get_cached_passphrase(&self, host: &str) -> Option<String> {
        if let Ok(cache) = self.session_cache.lock() {
            if let Some(p) = cache.get(host) {
                return Some(p.clone());
            }
        }
        if let Ok(rem) = self.remembered.lock() {
            if let Some(p) = rem.get(host) {
                return Some(p.clone());
            }
        }
        None
    }

    pub fn store_passphrase(&self, host: &str, passphrase: String, remember: bool) {
        if let Ok(mut cache) = self.session_cache.lock() {
            cache.insert(host.to_string(), passphrase.clone());
        }
        if remember {
            if let Ok(mut rem) = self.remembered.lock() {
                rem.insert(host.to_string(), passphrase);
                self.save_remembered(&rem);
            }
        }
    }

    pub fn clear_passphrase(&self, host: &str) {
        if let Ok(mut cache) = self.session_cache.lock() {
            cache.remove(host);
        }
        if let Ok(mut rem) = self.remembered.lock() {
            if rem.remove(host).is_some() {
                self.save_remembered(&rem);
            }
        }
    }

    pub fn rename_host(&self, old_host: &str, new_host: &str) {
        if old_host == new_host {
            return;
        }
        if let Ok(mut cache) = self.session_cache.lock() {
            if let Some(val) = cache.remove(old_host) {
                cache.insert(new_host.to_string(), val);
            }
        }
        if let Ok(mut rem) = self.remembered.lock() {
            if let Some(val) = rem.remove(old_host) {
                rem.insert(new_host.to_string(), val);
                self.save_remembered(&rem);
            }
        }
    }

    pub fn cancel_for_host(&self, host: &str) -> bool {
        let Ok(mut queue) = self.pending.lock() else {
            return false;
        };
        let before = queue.len();
        queue.retain(|req| {
            let keep = req.prompt.host != host;
            if !keep {
                let _ = req.tx.send(PassphraseReply::Cancel);
            }
            keep
        });
        queue.len() != before
    }

    pub fn submit(&self, submission: DesktopRemoteSshPassphraseSubmission) -> Result<bool, String> {
        let mut queue = self
            .pending
            .lock()
            .map_err(|_| "Passphrase prompt lock poisoned".to_string())?;
        let Some(answered) = queue
            .iter()
            .find(|req| req.prompt.request_id == submission.request_id)
            .map(|req| req.prompt.clone())
        else {
            return Ok(false);
        };
        let reply = if submission.canceled {
            PassphraseReply::Cancel
        } else if let Some(passphrase) = submission.passphrase {
            PassphraseReply::Submit {
                passphrase,
                remember: submission.remember,
            }
        } else {
            PassphraseReply::Cancel
        };
        // Two connections to one host ask for the same key: one answer serves both.
        queue.retain(|req| {
            let same_question =
                req.prompt.host == answered.host && req.prompt.prompt == answered.prompt;
            if same_question {
                let _ = req.tx.send(reply.clone());
            }
            !same_question
        });
        Ok(true)
    }

    /// Waits for the answer to a queued prompt. Its time starts when it is on screen. A prompt
    /// still behind others is given up when `stop` says that its `ssh` has ended.
    fn wait_for_reply(
        &self,
        request_id: &str,
        rx: &mpsc::Receiver<PassphraseReply>,
        stop: &AtomicBool,
    ) -> PassphraseReply {
        let mut shown_at: Option<Instant> = None;
        loop {
            match rx.recv_timeout(PROMPT_POLL_INTERVAL) {
                Ok(reply) => return reply,
                Err(mpsc::RecvTimeoutError::Disconnected) => return PassphraseReply::Cancel,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if shown_at.is_none()
                && self
                    .pending_prompt()
                    .is_some_and(|prompt| prompt.request_id == request_id)
            {
                shown_at = Some(Instant::now());
            }
            let give_up = match shown_at {
                Some(at) => at.elapsed() >= self.prompt_timeout,
                None => stop.load(Ordering::Relaxed),
            };
            if give_up {
                return PassphraseReply::Cancel;
            }
        }
    }

    /// Starts an ephemeral loopback askpass listener for one SSH command invocation.
    pub fn start_session(
        self: &Arc<Self>,
        host: &str,
        on_state_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Option<AskpassSession> {
        let listener = TcpListener::bind("127.0.0.1:0").ok()?;
        let port = listener.local_addr().ok()?.port();
        listener.set_nonblocking(true).ok()?;
        let token = Uuid::new_v4().simple().to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let used_cached = Arc::new(AtomicBool::new(false));
        let prompted_user = Arc::new(AtomicBool::new(false));

        let stop_thread = Arc::clone(&stop);
        let used_cached_thread = Arc::clone(&used_cached);
        let prompted_user_thread = Arc::clone(&prompted_user);
        let coordinator = Arc::clone(self);
        let host_owned = host.to_string();
        let token_thread = token.clone();
        let handle = std::thread::spawn(move || {
            let mut tried_cached = false;
            while !stop_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let closing = stream.try_clone();
                        Self::handle_client(
                            stream,
                            &coordinator,
                            &host_owned,
                            &token_thread,
                            &mut tried_cached,
                            &used_cached_thread,
                            &prompted_user_thread,
                            &on_state_change,
                            &stop_thread,
                        );
                        if let Ok(stream) = closing {
                            close_after_answer(stream);
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(15));
                    }
                    Err(_) => break,
                }
            }
        });

        Some(AskpassSession {
            port,
            token,
            stop,
            used_cached,
            prompted_user,
            handle: Some(handle),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_client(
        mut stream: TcpStream,
        coordinator: &Arc<Self>,
        host: &str,
        expected_token: &str,
        tried_cached: &mut bool,
        used_cached: &AtomicBool,
        prompted_user: &AtomicBool,
        on_state_change: &Arc<dyn Fn() + Send + Sync>,
        stop: &AtomicBool,
    ) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

        let mut reader = BufReader::new(match stream.try_clone() {
            Ok(s) => s,
            Err(_) => return,
        });
        let mut received_token = String::new();
        if reader.read_line(&mut received_token).is_err() {
            return;
        }
        if received_token.trim() != expected_token {
            let _ = stream.write_all(b"CANCEL\n");
            return;
        }
        let mut prompt_line = String::new();
        let _ = reader.read_line(&mut prompt_line);
        let prompt_text = prompt_line.trim().to_string();

        if !is_passphrase_prompt(&prompt_text) {
            let _ = stream.write_all(b"CANCEL\n");
            return;
        }

        // 1. Try cached/remembered passphrase once per SSH invocation.
        if !*tried_cached {
            if let Some(cached) = coordinator.get_cached_passphrase(host) {
                *tried_cached = true;
                used_cached.store(true, Ordering::SeqCst);
                let _ = write!(stream, "OK\n{cached}");
                let _ = stream.flush();
                return;
            }
        } else {
            // OpenSSH re-prompted after we supplied a cached passphrase -> it was wrong.
            coordinator.clear_passphrase(host);
        }

        // 2. Ask the user via popup dialog.
        prompted_user.store(true, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        let request_id = Uuid::new_v4().to_string();
        let error = if *tried_cached {
            Some("Incorrect passphrase. Please try again.".to_string())
        } else {
            None
        };
        let prompt = DesktopRemoteSshPassphrasePrompt {
            request_id: request_id.clone(),
            host: host.to_string(),
            prompt: if prompt_text.is_empty() {
                format!("Enter SSH key passphrase for {host}")
            } else {
                prompt_text
            },
            error,
        };
        if let Ok(mut queue) = coordinator.pending.lock() {
            queue.push_back(PendingPassphraseRequest { prompt, tx });
        }
        on_state_change();

        let mut reply = coordinator.wait_for_reply(&request_id, &rx, stop);

        // Without an answer the prompt is still queued: remove it, so the next one shows.
        let expired = coordinator.pending.lock().is_ok_and(|mut queue| {
            let before = queue.len();
            queue.retain(|req| req.prompt.request_id != request_id);
            queue.len() != before
        });
        if expired {
            on_state_change();
        } else if let Ok(late) = rx.try_recv() {
            // Answered in the moment it timed out.
            reply = late;
        }

        match reply {
            PassphraseReply::Submit {
                passphrase,
                remember,
            } => {
                *tried_cached = true;
                coordinator.store_passphrase(host, passphrase.clone(), remember);
                let _ = write!(stream, "OK\n{passphrase}");
                let _ = stream.flush();
            }
            PassphraseReply::Cancel => {
                let _ = stream.write_all(b"CANCEL\n");
                let _ = stream.flush();
            }
        }
    }
}

pub struct AskpassSession {
    port: u16,
    token: String,
    stop: Arc<AtomicBool>,
    used_cached: Arc<AtomicBool>,
    prompted_user: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl AskpassSession {
    /// True when this session served a cached/remembered passphrase and OpenSSH never
    /// reached the interactive re-prompt (e.g. an auth failure with a single attempt).
    pub fn used_cached_without_prompt(&self) -> bool {
        self.used_cached.load(Ordering::SeqCst) && !self.prompted_user.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub fn port(&self) -> u16 {
        self.port
    }

    #[cfg(test)]
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Configures `cmd` to invoke this desktop executable as `SSH_ASKPASS` for key passphrases.
    /// Must be called BEFORE `SSH_BASE_OPTIONS` are pushed so `BatchMode=no` wins (OpenSSH
    /// uses first-match-wins for `-o` options).
    ///
    /// `NumberOfPasswordPrompts=3` is critical so when a cached/remembered passphrase is wrong,
    /// OpenSSH re-invokes `SSH_ASKPASS` instead of immediately exiting 255 — letting the
    /// coordinator clear the stale passphrase and open the popup dialog on the second attempt.
    pub fn apply_to_command(&self, cmd: &mut Command) {
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        cmd.args([
            "-o",
            "BatchMode=no",
            "-o",
            "PasswordAuthentication=no",
            "-o",
            "KbdInteractiveAuthentication=no",
            "-o",
            "NumberOfPasswordPrompts=3",
        ]);
        cmd.env("SSH_ASKPASS", exe);
        cmd.env("SSH_ASKPASS_REQUIRE", "force");
        cmd.env("DISPLAY", "saint-askpass:0");
        cmd.env(ASKPASS_PORT_ENV, self.port.to_string());
        cmd.env(ASKPASS_TOKEN_ENV, &self.token);
    }
}

pub(crate) fn is_ssh_auth_or_passphrase_failure(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("permission denied")
        || lower.contains("publickey")
        || lower.contains("authentication failed")
        || lower.contains("incorrect passphrase")
        || lower.contains("bad passphrase")
        || lower.contains("load key")
        || lower.contains("passphrase")
}

impl Drop for AskpassSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_and_reuses_passphrase_across_restarts_and_clears_on_wrong_retry() {
        let dir = std::env::temp_dir().join(format!("saint-askpass-test-{}", Uuid::new_v4()));
        let _ = std::fs::create_dir_all(&dir);
        let coord = Arc::new(SshPassphraseCoordinator::new(&dir));
        let notified = Arc::new(AtomicBool::new(false));
        let notified_cb = Arc::clone(&notified);
        let session = coord
            .start_session(
                "prod-box",
                Arc::new(move || {
                    notified_cb.store(true, Ordering::SeqCst);
                }),
            )
            .expect("session");

        let port = session.port();
        let token = session.token().to_string();

        // 1. First askpass call with no cached passphrase prompts the user.
        let coord_submit = Arc::clone(&coord);
        let responder = std::thread::spawn(move || {
            for _ in 0..100 {
                if let Some(prompt) = coord_submit.pending_prompt() {
                    assert_eq!(prompt.host, "prod-box");
                    assert!(prompt.error.is_none());
                    coord_submit
                        .submit(DesktopRemoteSshPassphraseSubmission {
                            request_id: prompt.request_id,
                            passphrase: Some("s3cr3t!".to_string()),
                            remember: true,
                            canceled: false,
                        })
                        .expect("submit");
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("never received pending passphrase prompt");
        });

        let got = request_passphrase_from_coordinator(
            port,
            &token,
            "Enter passphrase for key '/home/u/.ssh/id_ed25519':",
        )
        .expect("askpass client");
        responder.join().unwrap();
        assert_eq!(got.as_deref(), Some("s3cr3t!"));
        assert!(notified.load(Ordering::SeqCst));
        drop(session);

        // 2. Reloaded coordinator from disk serves the remembered passphrase without prompting!
        let coord2 = Arc::new(SshPassphraseCoordinator::new(&dir));
        let session2 = coord2
            .start_session("prod-box", Arc::new(|| {}))
            .expect("session2");
        let got2 = request_passphrase_from_coordinator(
            session2.port(),
            session2.token(),
            "Enter passphrase for key '/home/u/.ssh/id_ed25519':",
        )
        .expect("askpass client 2");
        assert_eq!(got2.as_deref(), Some("s3cr3t!"));
        assert!(coord2.pending_prompt().is_none());

        // 3. Non-passphrase prompt (e.g. host key) is immediately rejected.
        let non_pass = request_passphrase_from_coordinator(
            session2.port(),
            session2.token(),
            "Are you sure you want to continue connecting (yes/no)?",
        )
        .expect("non-passphrase");
        assert_eq!(non_pass, None);
        assert!(session2.used_cached_without_prompt());

        // 4. Overwriting a saved passphrase updates both session cache and persisted disk store.
        coord2.store_passphrase("prod-box", "n3w-p@ss!".to_string(), true);
        let coord3 = Arc::new(SshPassphraseCoordinator::new(&dir));
        assert!(coord3.has_remembered_passphrase("prod-box"));
        assert_eq!(
            coord3.get_cached_passphrase("prod-box").as_deref(),
            Some("n3w-p@ss!")
        );

        // 5. apply_to_command configures NumberOfPasswordPrompts=3 so OpenSSH re-prompts on wrong cached passphrase.
        let mut cmd = Command::new("ssh");
        session2.apply_to_command(&mut cmd);
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"BatchMode=no".to_string()));
        assert!(args.contains(&"NumberOfPasswordPrompts=3".to_string()));

        drop(session2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    const KEY_PROMPT: &str = "Enter passphrase for key '/home/u/.ssh/id_ed25519':";

    /// A coordinator in a scratch folder, removed with the returned guard.
    fn scratch_coordinator(
        prompt_timeout: Duration,
    ) -> (ScratchDir, Arc<SshPassphraseCoordinator>) {
        let dir = std::env::temp_dir().join(format!("saint-askpass-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut coord = SshPassphraseCoordinator::new(&dir);
        coord.prompt_timeout = prompt_timeout;
        (ScratchDir(dir), Arc::new(coord))
    }

    struct ScratchDir(PathBuf);

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn ask(session: &AskpassSession) -> std::thread::JoinHandle<Option<String>> {
        let (port, token) = (session.port(), session.token().to_string());
        std::thread::spawn(move || {
            request_passphrase_from_coordinator(port, &token, KEY_PROMPT).expect("askpass client")
        })
    }

    fn wait_until(what: &str, ready: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready() {
            assert!(Instant::now() < deadline, "never happened: {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn shown_host(coord: &SshPassphraseCoordinator) -> Option<String> {
        coord.pending_prompt().map(|prompt| prompt.host)
    }

    fn answer(coord: &SshPassphraseCoordinator, passphrase: Option<&str>) {
        let prompt = coord.pending_prompt().expect("a prompt on screen");
        let submitted = coord.submit(DesktopRemoteSshPassphraseSubmission {
            request_id: prompt.request_id,
            passphrase: passphrase.map(str::to_string),
            remember: false,
            canceled: passphrase.is_none(),
        });
        assert_eq!(submitted, Ok(true));
    }

    #[test]
    fn prompts_of_several_hosts_wait_for_each_other() {
        let (_dir, coord) = scratch_coordinator(PROMPT_TIMEOUT);
        let start = |host| coord.start_session(host, Arc::new(|| {})).unwrap();
        let (one, two, three) = (start("one"), start("two"), start("three"));

        let asked_one = ask(&one);
        wait_until("one shows", || shown_host(&coord).as_deref() == Some("one"));
        let asked_two = ask(&two);
        wait_until("two waits", || coord.has_pending_prompt_for("two"));
        let asked_three = ask(&three);
        wait_until("three waits", || coord.has_pending_prompt_for("three"));
        assert_eq!(shown_host(&coord).as_deref(), Some("one"));

        answer(&coord, Some("pass-one"));
        assert_eq!(asked_one.join().unwrap().as_deref(), Some("pass-one"));
        assert_eq!(shown_host(&coord).as_deref(), Some("two"));
        // Cancelling one host must not touch the next.
        answer(&coord, None);
        assert_eq!(asked_two.join().unwrap(), None);
        assert_eq!(shown_host(&coord).as_deref(), Some("three"));
        answer(&coord, Some("pass-three"));
        assert_eq!(asked_three.join().unwrap().as_deref(), Some("pass-three"));
        assert!(coord.pending_prompt().is_none());
    }

    #[test]
    fn a_waiting_prompt_gets_its_full_time_after_the_one_before_expires() {
        let (_dir, coord) = scratch_coordinator(Duration::from_millis(600));
        let notified = Arc::new(AtomicBool::new(false));
        let on_change = Arc::clone(&notified);
        let one = coord
            .start_session(
                "one",
                Arc::new(move || on_change.store(true, Ordering::SeqCst)),
            )
            .unwrap();
        let two = coord.start_session("two", Arc::new(|| {})).unwrap();

        let asked_one = ask(&one);
        wait_until("one shows", || shown_host(&coord).as_deref() == Some("one"));
        let asked_two = ask(&two);
        wait_until("two waits", || coord.has_pending_prompt_for("two"));
        notified.store(false, Ordering::SeqCst);

        assert_eq!(asked_one.join().unwrap(), None);
        assert!(
            notified.load(Ordering::SeqCst),
            "the window must show the next"
        );
        // Longer than the time already spent waiting would leave of its own 600 ms.
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(shown_host(&coord).as_deref(), Some("two"));
        answer(&coord, Some("pass-two"));
        assert_eq!(asked_two.join().unwrap().as_deref(), Some("pass-two"));
    }

    #[test]
    fn one_answer_serves_both_connections_to_a_host_and_ended_ssh_leaves_the_queue() {
        let (_dir, coord) = scratch_coordinator(PROMPT_TIMEOUT);
        let start = |host| coord.start_session(host, Arc::new(|| {})).unwrap();
        let (first, second, other) = (start("box"), start("box"), start("other"));
        let queued = || coord.pending.lock().unwrap().len();

        let asked_first = ask(&first);
        wait_until("first shows", || queued() == 1);
        let asked_other = ask(&other);
        wait_until("other waits", || queued() == 2);
        let asked_second = ask(&second);
        wait_until("second waits", || queued() == 3);

        // The `ssh` of the waiting host ends: its session must not wait for the shown prompt.
        drop(other);
        assert_eq!(asked_other.join().unwrap(), None);
        assert_eq!(queued(), 2);

        answer(&coord, Some("shared"));
        assert_eq!(asked_first.join().unwrap().as_deref(), Some("shared"));
        assert_eq!(asked_second.join().unwrap().as_deref(), Some("shared"));
        assert_eq!(queued(), 0);
    }
}
