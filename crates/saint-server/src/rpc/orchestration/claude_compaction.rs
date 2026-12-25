//! Compacts a copy of a Claude conversation while the thread waits, so that a turn that would
//! fill the context window does not have to wait for it (TypeScript
//! `claudeBackgroundCompaction`). The conversation itself is never touched: the next turn
//! resumes the copy, or drops it when anything happened in between.

use std::{
    collections::HashMap,
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::{
    process::Command,
    sync::{oneshot, watch},
};
use uuid::Uuid;

use super::claude_live::{control_request, ClaudeProcess};
use crate::provider_runtime::build_spawn_command;

const COPY_LIMIT: Duration = Duration::from_secs(120);
const SETTINGS_TIMEOUT: Duration = Duration::from_secs(5);
/// Claude reports a turn before its transcript is on disk.
const TRANSCRIPT_DELAYS: [u64; 5] = [0, 100, 300, 800, 1_500];
const MAX_TRANSCRIPT_BYTES: u64 = 64 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;

/// A new message makes the copy useless, so only start early if another turn like the last one
/// would fill the window.
fn is_due(used: f64, threshold: f64, previous: Option<f64>, retained: f64) -> bool {
    if threshold <= retained {
        return false;
    }
    let filled = (used - retained) / (threshold - retained);
    let growth = previous.map_or(0.0, |previous| (used - previous).max(0.0));
    filled >= 0.65 && (used + growth >= threshold || filled >= 0.95)
}

/// Where the conversation stood when the turn ended.
#[derive(Debug, Clone)]
pub(super) struct Cut {
    pub session_id: String,
    pub assistant_uuid: String,
    pub threshold: f64,
    pub model_selection: Value,
}

/// How the thread's own Claude was started, without what belongs to the conversation.
#[derive(Clone)]
pub(super) struct Launch {
    program: OsString,
    env: Vec<(OsString, Option<OsString>)>,
    cwd: PathBuf,
    config_dir: PathBuf,
}

impl Launch {
    pub fn of(cmd: &Command, home_dir: &Path) -> Option<Self> {
        let cmd = cmd.as_std();
        let env: Vec<_> = cmd
            .get_envs()
            .map(|(name, value)| (name.to_owned(), value.map(ToOwned::to_owned)))
            .collect();
        let own = env.iter().find(|(name, _)| name == "CLAUDE_CONFIG_DIR");
        let config_dir = match own {
            Some((_, value)) => value.clone(),
            None => std::env::var_os("CLAUDE_CONFIG_DIR"),
        };
        Some(Self {
            program: cmd.get_program().to_owned(),
            cwd: cmd.get_current_dir()?.to_path_buf(),
            config_dir: config_dir
                .filter(|dir| !dir.is_empty())
                .map_or_else(|| home_dir.join(".claude"), PathBuf::from),
            env,
        })
    }

    fn command(&self) -> Command {
        let mut command = build_spawn_command(Path::new(&self.program));
        for (name, value) in &self.env {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        command.current_dir(&self.cwd);
        command
    }

    /// Whether the user's settings files let a copy run as the conversation does. The copy
    /// reads none of them.
    fn settings_allow_copy(&self) -> bool {
        let project = self.cwd.ancestors().flat_map(|dir| {
            let dir = dir.join(".claude");
            [dir.join("settings.json"), dir.join("settings.local.json")]
        });
        std::iter::once(self.config_dir.join("settings.json"))
            .chain(project)
            .all(|file| {
                use std::io::ErrorKind::{NotADirectory, NotFound};
                let text = match std::fs::read_to_string(&file) {
                    Ok(text) => text,
                    Err(error) => return matches!(error.kind(), NotFound | NotADirectory),
                };
                serde_json::from_str::<Value>(&text).is_ok_and(|settings| {
                    settings.is_object()
                        && settings.get("precomputeCompactionEnabled").is_none()
                        && settings["autoCompactEnabled"] != false
                        && !reroutes(&settings)
                })
            })
    }
}

/// Settings that send Claude to another account or service, which the copy would not follow.
fn reroutes(settings: &Value) -> bool {
    const KEYS: [&str; 9] = [
        "apiKeyHelper",
        "proxyAuthHelper",
        "awsCredentialExport",
        "awsAuthRefresh",
        "gcpAuthRefresh",
        "forceLoginMethod",
        "forceLoginOrgUUID",
        "forceLoginGatewayUrl",
        "allowedProviders",
    ];
    const ENV: [&str; 11] = [
        "ANTHROPIC_",
        "CLAUDE_CODE_",
        "AWS_",
        "GOOGLE_",
        "CLOUDSDK_",
        "AZURE_",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "NODE_EXTRA_CA_CERTS",
    ];
    KEYS.iter().any(|key| settings.get(key).is_some())
        || settings["env"].as_object().is_some_and(|env| {
            env.keys().any(|name| {
                let name = name.to_ascii_uppercase();
                ENV.iter().any(|prefix| name.starts_with(prefix))
            })
        })
}

/// Whether a copy may be made for this process. Turns off the compaction Claude itself may
/// prepare, because only one of the two should spend tokens on it.
pub(super) async fn allow_copy(process: &mut ClaudeProcess, launch: &Launch) -> bool {
    let from_files = launch.clone();
    let files = tokio::task::spawn_blocking(move || from_files.settings_allow_copy());
    if !files.await.unwrap_or(false) {
        return false;
    }
    let ask = async {
        let get = json!({ "subtype": "get_settings" });
        let (stdin, lines) = (&mut process.stdin, &mut process.lines);
        let before = control_request(stdin, lines, get.clone(), SETTINGS_TIMEOUT).await?;
        let effective = before["effective"].as_object()?;
        let effective = Value::Object(effective.clone());
        if reroutes(&effective) || effective["autoCompactEnabled"] == false {
            return None;
        }
        if effective["precomputeCompactionEnabled"] == false {
            // Off already: by an earlier copy, or by the user, who then wants none at all.
            return process.session.precompute_off.then_some(());
        }
        let off = json!({
            "subtype": "apply_flag_settings",
            "settings": { "precomputeCompactionEnabled": false },
        });
        control_request(stdin, lines, off, SETTINGS_TIMEOUT).await?;
        let after = control_request(stdin, lines, get, SETTINGS_TIMEOUT).await?;
        process.session.precompute_off = after["effective"]["precomputeCompactionEnabled"] == false;
        process.session.precompute_off.then_some(())
    };
    ask.await.is_some()
}

// ---------------------------------------------------------------------------
// Transcripts
// ---------------------------------------------------------------------------

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn read_transcript(path: &Path) -> Option<Vec<u8>> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    (meta.is_file() && meta.len() <= MAX_TRANSCRIPT_BYTES).then_some(())?;
    std::fs::read(path).ok()
}

fn rows(bytes: &[u8]) -> Option<Vec<Value>> {
    bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.trim_ascii().is_empty())
        .map(|line| serde_json::from_slice(line).ok())
        .collect()
}

/// A resumed copy could receive what this work reports to the conversation.
fn is_background_work(row: &Value) -> bool {
    row["toolUseResult"]["backgroundTaskId"].is_string()
        || row["attachment"]["type"] == "queued_command"
}

/// Whether the conversation ends at a finished answer, `assistant_uuid`.
fn ends_at(rows: &[Value], session_id: &str, assistant_uuid: &str) -> bool {
    let main = || rows.iter().filter(|row| row["isSidechain"] != true);
    let last = main().rev().find(|row| {
        matches!(row["type"].as_str(), Some("user" | "assistant"))
            || row["subtype"] == "compact_boundary"
    });
    let reason = |row: &Value| row["message"]["stop_reason"].as_str().map(str::to_string);
    !main().any(is_background_work)
        && last.is_some_and(|row| {
            row["type"] == "assistant"
                && row["uuid"] == assistant_uuid
                && row["sessionId"] == session_id
                && matches!(reason(row).as_deref(), Some("end_turn" | "stop_sequence"))
        })
}

/// Whether the copy holds the conversation up to `assistant_uuid`, then its summary and the
/// records of `/compact`, and nothing else.
fn is_compacted_copy(rows: &[Value], copy_id: &str, assistant_uuid: &str) -> bool {
    let cut = rows
        .iter()
        .rposition(|row| row["type"] == "assistant" && row["isSidechain"] != true);
    let Some(cut) = cut.filter(|at| rows[*at]["uuid"] == assistant_uuid) else {
        return false;
    };
    let own = |row: &Value| row["sessionId"].as_str().map_or(true, |id| id == copy_id);
    if !rows.iter().all(own) {
        return false;
    }
    let mut boundary: Option<&Value> = None;
    let mut summarized = false;
    for row in &rows[cut + 1..] {
        if is_background_work(row) {
            return false;
        }
        if row["subtype"] == "compact_boundary" {
            if boundary.is_some() || row["compactMetadata"]["trigger"] != "manual" {
                return false;
            }
            boundary = Some(&row["uuid"]).filter(|uuid| uuid.is_string());
        } else if row["type"] == "user" {
            let Some(text) = row["message"]["content"].as_str() else {
                return false;
            };
            if row["isCompactSummary"] == true {
                let follows = boundary.is_some_and(|boundary| row["parentUuid"] == *boundary);
                if summarized || !follows || text.trim().is_empty() {
                    return false;
                }
                summarized = true;
            } else if ![
                "<local-command-caveat>",
                "<local-command-stdout>",
                "<command-name>/compact</command-name>",
            ]
            .iter()
            .any(|own| text.starts_with(own))
            {
                return false;
            }
        }
    }
    summarized
}

/// The copy's file. Dropping it deletes the file, unless someone continued the copy.
struct CopyFile {
    path: PathBuf,
    /// Its content once compacted. Until then only this server knows the copy.
    hash: Option<String>,
    kept: bool,
}

impl Drop for CopyFile {
    fn drop(&mut self) {
        if self.kept {
            return;
        }
        let ours = match (&self.hash, read_transcript(&self.path)) {
            (Some(hash), Some(bytes)) => digest(&bytes) == *hash,
            (None, Some(_)) => true,
            (_, None) => false,
        };
        if ours {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// A compacted copy that a turn can continue instead of the conversation.
pub(super) struct Ready {
    pub copy_id: String,
    /// Tokens left after compacting.
    pub after: f64,
    cut: Cut,
    launch: Launch,
    source: PathBuf,
    source_hash: String,
    file: CopyFile,
}

impl Ready {
    /// Whether the copy still stands for the conversation this turn continues.
    pub async fn replaces(self, session_id: Option<&str>, model_selection: &Value) -> Option<Self> {
        if session_id != Some(self.cut.session_id.as_str())
            || *model_selection != self.cut.model_selection
        {
            return None;
        }
        let check = move || {
            let same = |path: &Path, hash: &str| {
                read_transcript(path).is_some_and(|bytes| digest(&bytes) == hash)
            };
            let copy = self.file.hash.as_deref()?;
            (same(&self.source, &self.source_hash)
                && same(&self.file.path, copy)
                && self.launch.settings_allow_copy())
            .then_some(self)
        };
        tokio::task::spawn_blocking(check).await.ok().flatten()
    }

    /// The thread continues in the copy now.
    pub fn keep(&mut self) {
        self.file.kept = true;
    }
}

/// Copies the conversation and compacts the copy. Stops without a copy when `until` ends.
async fn prepare(
    launch: Launch,
    cut: Cut,
    model: String,
    until: impl std::future::Future<Output = ()>,
) -> Result<Ready, &'static str> {
    let file_name = format!("{}.jsonl", cut.session_id);
    let projects = launch.config_dir.join("projects");
    let mut source = None;
    for delay in TRANSCRIPT_DELAYS {
        tokio::time::sleep(Duration::from_millis(delay)).await;
        let (projects, name, cut) = (projects.clone(), file_name.clone(), cut.clone());
        let read = move || {
            let mut dirs = std::fs::read_dir(projects).ok()?.flatten();
            let path = dirs.find_map(|dir| Some(dir.path().join(&name)).filter(|p| p.is_file()))?;
            let bytes = read_transcript(&path)?;
            ends_at(&rows(&bytes)?, &cut.session_id, &cut.assistant_uuid)
                .then(|| (path, digest(&bytes)))
        };
        source = tokio::task::spawn_blocking(read).await.ok().flatten();
        if source.is_some() {
            break;
        }
    }
    let (source, source_hash) = source.ok_or("the transcript does not end at a finished answer")?;
    let copy_id = Uuid::new_v4().to_string();
    // From here on the file is deleted on every way out.
    let mut file = CopyFile {
        path: source.with_file_name(format!("{copy_id}.jsonl")),
        hash: None,
        kept: false,
    };
    let mut command = launch.command();
    command
        .args(["-p", "/compact", "--resume", &cut.session_id])
        .args(["--fork-session", "--session-id", &copy_id])
        .args(["--output-format", "stream-json", "--verbose"])
        .args(["--model", &model, "--setting-sources", "", "--tools", ""])
        .args(["--strict-mcp-config", "--permission-mode", "dontAsk"])
        .arg("--settings")
        .arg(json!({ "disableAllHooks": true, "precomputeCompactionEnabled": false }).to_string());
    let finished = crate::bounded_command::run(command, until, MAX_OUTPUT_BYTES)
        .await
        .map_err(|_| "Claude could not be started or read")?;
    if finished.stopped {
        return Err("it was stopped");
    }
    let (before, after) =
        confirmed(&finished.stdout, &copy_id).ok_or("Claude did not confirm the compaction")?;
    if after >= before || after >= cut.threshold {
        return Err("the copy is not smaller");
    }
    let assistant_uuid = cut.assistant_uuid.clone();
    let check = move || {
        let bytes = read_transcript(&file.path)?;
        is_compacted_copy(&rows(&bytes)?, &copy_id, &assistant_uuid).then_some(())?;
        file.hash = Some(digest(&bytes));
        Some((copy_id, file))
    };
    let checked = tokio::task::spawn_blocking(check).await.ok().flatten();
    let (copy_id, file) = checked.ok_or("the copy holds something else")?;
    Ok(Ready {
        copy_id,
        after,
        cut,
        launch,
        source,
        source_hash,
        file,
    })
}

/// Tokens before and after, when Claude compacted. A `/compact` that did nothing also ends in
/// success, so only the boundary tells.
pub(super) fn confirmed(output: &str, copy_id: &str) -> Option<(f64, f64)> {
    let mut counts = None;
    for line in output.lines() {
        let Ok(line) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if line["subtype"] == "compact_boundary" {
            let count = |key: &str| line["compact_metadata"][key].as_f64().filter(|n| *n > 0.0);
            if counts.is_some() || line["session_id"] != copy_id {
                return None;
            }
            counts = Some((count("pre_tokens")?, count("post_tokens")?));
        } else if line["type"] == "result" {
            let succeeded = line["subtype"] == "success" && line["is_error"] == false;
            return counts.filter(|_| succeeded && line["session_id"] == copy_id);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// The copies of this server
// ---------------------------------------------------------------------------

struct Job {
    id: Uuid,
    /// Dropping it stops the copy.
    _cancel: oneshot::Sender<()>,
    cwd: PathBuf,
    /// Closes when no process of the copy is left.
    ended: watch::Receiver<()>,
}

#[derive(Default)]
struct Thread {
    previous: Option<f64>,
    last_attempt: Option<f64>,
    retained: f64,
    job: Option<Job>,
    ready: Option<Ready>,
}

#[derive(Clone, Default)]
pub(super) struct Compactions(Arc<Mutex<HashMap<String, Thread>>>);

impl Compactions {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Thread>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes in what a turn left in the window. Returns whether to make a copy now.
    pub fn observe(&self, thread_id: &str, used: f64, threshold: f64) -> bool {
        let mut threads = self.lock();
        let thread = threads.entry(thread_id.to_string()).or_default();
        let due = is_due(used, threshold, thread.previous, thread.retained);
        thread.previous = Some(used);
        // After an attempt that led to nothing, wait for another 5% of the window.
        let again = thread
            .last_attempt
            .map_or(true, |last| used >= last + 0.05 * threshold);
        if !due || !again || thread.job.is_some() || thread.ready.is_some() {
            return false;
        }
        thread.last_attempt = Some(used);
        true
    }

    pub fn start(&self, thread_id: &str, launch: Launch, cut: Cut, model: String) {
        let id = Uuid::new_v4();
        let (cancel, cancelled) = oneshot::channel();
        let (running, ended) = watch::channel(());
        let job = Job {
            id,
            _cancel: cancel,
            cwd: launch.cwd.clone(),
            ended,
        };
        let known = self
            .lock()
            .get_mut(thread_id)
            .map(|thread| thread.job = Some(job));
        if known.is_none() {
            return;
        }
        let (threads, thread_id) = (self.clone(), thread_id.to_string());
        tokio::spawn(async move {
            let until = async {
                let _ = tokio::time::timeout(COPY_LIMIT, cancelled).await;
            };
            let prepared = prepare(launch, cut, model, until).await;
            drop(running);
            let mut threads = threads.lock();
            // Without its own job the copy is not wanted any more, and dropping it deletes it.
            let current = threads
                .get_mut(&thread_id)
                .filter(|thread| thread.job.as_ref().is_some_and(|job| job.id == id));
            if let Some(thread) = current {
                thread.job = None;
                match prepared {
                    Ok(ready) => thread.ready = Some(ready),
                    Err(reason) => {
                        tracing::warn!(%thread_id, reason, "claude background compaction failed")
                    }
                }
            }
        });
    }

    /// The copy for a turn that starts now. Any other is out of date after it.
    pub fn take(&self, thread_id: &str) -> Option<Ready> {
        let mut threads = self.lock();
        let thread = threads.get_mut(thread_id)?;
        thread.job = None;
        thread.ready.take()
    }

    /// The conversation was compacted and holds `retained` tokens now.
    pub fn reset(&self, thread_id: &str, retained: f64) {
        let compacted = Thread {
            retained,
            ..Default::default()
        };
        self.lock().insert(thread_id.to_string(), compacted);
    }

    /// Forgets the thread, and with it its copy.
    pub fn forget(&self, thread_id: &str) {
        let forgotten = self.lock().remove(thread_id);
        drop(forgotten);
    }

    pub async fn forget_and_wait(&self, thread_id: &str) {
        let job = self.lock().remove(thread_id).and_then(|thread| thread.job);
        if let Some(job) = job {
            job.stop().await;
        }
    }

    /// Stops the copies whose process works inside a directory.
    pub async fn stop_where(&self, inside: impl Fn(&Path) -> bool) {
        let jobs: Vec<Job> = self
            .lock()
            .values_mut()
            .filter(|thread| thread.job.as_ref().is_some_and(|job| inside(&job.cwd)))
            .filter_map(|thread| thread.job.take())
            .collect();
        for job in jobs {
            job.stop().await;
        }
    }

    #[cfg(test)]
    #[cfg_attr(windows, allow(dead_code))]
    pub fn is_ready(&self, thread_id: &str) -> bool {
        let threads = self.lock();
        threads
            .get(thread_id)
            .is_some_and(|thread| thread.ready.is_some())
    }

    #[cfg(test)]
    #[cfg_attr(windows, allow(dead_code))]
    pub fn is_running(&self, thread_id: &str) -> bool {
        let threads = self.lock();
        threads
            .get(thread_id)
            .is_some_and(|thread| thread.job.is_some())
    }
}

impl Job {
    async fn stop(self) {
        let mut ended = self.ended;
        drop(self._cancel);
        let _ = ended.changed().await;
    }
}

#[cfg(all(test, unix))]
#[path = "claude_compaction_tests.rs"]
mod tests;
