//! Flow verification gates (TypeScript `flow/gateRunner.ts` plus the gate half of
//! `FlowService`). Saint runs a node's gate command itself, in the folder the node worked in,
//! instead of trusting the agent's "tests pass", and flags edits to protected paths made since
//! the node started. Gate processes run inside a contained process tree so cancelling a flow
//! stops the whole gate, not only its shell.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::sync::watch;

use super::{
    FLOW_ACTOR, FLOW_MUTATIONS, NodeDecision, apply_flow_node_decision, flow_db, load_flow,
    now_iso, record_ledger, tick_flow,
};
use crate::{AppState, rpc_ws::RpcError};

pub(super) const FLOW_GATE_DEFAULT_TIMEOUT_MS: u64 = 20 * 60_000;
const GATE_OUTPUT_LIMIT_BYTES: usize = 4 * 1024 * 1024;
/// Share of passing gate runs re-run at once to catch flaky or gamed passes.
pub(super) const FLOW_GATE_DEFAULT_RESAMPLE_RATE: f64 = 0.1;
/// Always protected: the flow definitions that decide what a gate is.
const FLOW_ALWAYS_PROTECTED: &[&str] = &["flows/**"];
const GIT_TIMEOUT: Duration = Duration::from_secs(60);
/// After a kill, how long the output readers may take to drain before they are dropped.
pub(crate) const KILL_DRAIN_GRACE: Duration = Duration::from_secs(2);

/// Ambient provider credentials a gate never inherits (TypeScript `PROVIDER_CREDENTIAL_KEYS`).
const PROVIDER_CREDENTIAL_KEYS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "OPENAI_API_KEY",
    "XAI_API_KEY",
    "GROK_CODE_XAI_API_KEY",
    "FACTORY_API_KEY",
    "CURSOR_API_KEY",
    "DEVIN_API_KEY",
    "WINDSURF_API_KEY",
    "DOCKER_AUTH_CONFIG",
];

/// Injection hooks a launched program must not inherit (TypeScript
/// `INHERITED_NATIVE_CAPABILITY_KEYS`).
const INHERITED_NATIVE_CAPABILITY_KEYS: &[&str] = &[
    "BUN_OPTIONS",
    "ELECTRON_RUN_AS_NODE",
    "NODE_OPTIONS",
    "NODE_PATH",
    "NODE_REPL_SANDBOX_ALLOWED_UNIX_SOCKETS",
];

#[derive(Debug, Clone, PartialEq)]
pub(super) struct FlowGateResult {
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub duration_ms: u64,
    pub output: String,
    pub protected_edits: Vec<String>,
}

fn failed_gate(output: String) -> FlowGateResult {
    FlowGateResult {
        passed: false,
        exit_code: None,
        timed_out: false,
        cancelled: false,
        duration_ms: 0,
        output,
        protected_edits: Vec::new(),
    }
}

/// Whether a variable belongs to Saint or changes how a Node child starts, and so must not
/// reach a program Saint runs (TypeScript `stripSaintControlPlaneEnvironment`).
pub(crate) fn is_control_plane_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.starts_with("SAINT_") || INHERITED_NATIVE_CAPABILITY_KEYS.contains(&upper.as_str())
}

/// Environment without Saint control-plane keys, injection hooks, or provider credentials
/// (TypeScript `withoutProviderCredentialEnvironment(stripSaintControlPlaneEnvironment(env))`).
pub(crate) fn sanitized_gate_environment() -> Vec<(String, String)> {
    std::env::vars()
        .filter(|(key, _)| {
            !is_control_plane_key(key)
                && !PROVIDER_CREDENTIAL_KEYS.contains(&key.to_ascii_uppercase().as_str())
        })
        .collect()
}

/// `**` crosses directories, `*` stays within one; anything else is literal.
fn protected_path_pattern(glob: &str) -> regex::Regex {
    let source = glob
        .split("**")
        .map(|part| {
            part.split('*')
                .map(regex::escape)
                .collect::<Vec<_>>()
                .join("[^/]*")
        })
        .collect::<Vec<_>>()
        .join(".*");
    regex::Regex::new(&format!("^{source}$")).unwrap_or_else(|_| {
        // `regex::escape` makes every literal safe, so this only guards future edits.
        regex::Regex::new("^$").expect("empty pattern compiles")
    })
}

pub(super) fn match_protected_paths(changed: &[String], globs: &[String]) -> Vec<String> {
    let patterns: Vec<regex::Regex> = FLOW_ALWAYS_PROTECTED
        .iter()
        .map(|g| (*g).to_string())
        .chain(globs.iter().cloned())
        .map(|g| protected_path_pattern(&g))
        .collect();
    changed
        .iter()
        .filter(|file| patterns.iter().any(|p| p.is_match(file)))
        .cloned()
        .collect()
}

/// Whether this pass is re-run (`random` is injectable for tests).
pub(super) fn should_resample_gate(gate: &Value, passed: bool, random: f64) -> bool {
    passed
        && random
            < gate["resampleRate"]
                .as_f64()
                .unwrap_or(FLOW_GATE_DEFAULT_RESAMPLE_RATE)
}

pub(super) fn summarize_gate_failure(
    cmd: &str,
    exit_code: Option<i32>,
    timed_out: bool,
    output: &str,
    evidence: &str,
) -> String {
    let lines: Vec<&str> = output.trim_end().split('\n').collect();
    let tail = lines[lines.len().saturating_sub(60)..].join("\n");
    let status = if timed_out {
        "timed out".to_string()
    } else {
        match exit_code {
            Some(code) => format!("exited {code}"),
            None => "exited without a code".to_string(),
        }
    };
    [
        format!(
            "Gate `{cmd}` {status}. Last {} of {} lines (full log: {evidence}):",
            lines.len().min(60),
            lines.len()
        ),
        "```".to_string(),
        tail,
        "```".to_string(),
    ]
    .join("\n")
}

/// TypeScript `decideNodeAfterTurn` for a gate outcome.
pub(super) fn decide_node_after_gate(
    mode: Option<&str>,
    attempts: u64,
    max_refix: Option<u64>,
    passed: bool,
    protected_edits: &[String],
    summary: String,
) -> NodeDecision {
    let mode = mode.unwrap_or("manual");
    let automatic = matches!(mode, "auto_refix" | "autopilot");
    let can_refix = automatic && attempts <= max_refix.unwrap_or(super::FLOW_DEFAULT_MAX_REFIX);
    if !protected_edits.is_empty() {
        return NodeDecision::NeedsYou {
            reason: format!(
                "Edited protected files: {}. Review the test diff.",
                protected_edits.join(", ")
            ),
            counts_as_failure: false,
        };
    }
    if passed {
        return if mode == "gate_hold" {
            NodeDecision::NeedsYou {
                reason: "Gate passed; waiting for review.".to_string(),
                counts_as_failure: false,
            }
        } else {
            NodeDecision::Settle
        };
    }
    if can_refix {
        return NodeDecision::Refix { failure: summary };
    }
    NodeDecision::NeedsYou {
        reason: if automatic {
            format!("Gate still failing after {attempts} attempts.")
        } else {
            "Gate failed.".to_string()
        },
        counts_as_failure: true,
    }
}

// ---------------------------------------------------------------------------
// Git helpers
// ---------------------------------------------------------------------------

struct GitOutput {
    code: Option<i32>,
    stdout: String,
}

async fn git(cwd: &Path, args: &[&str]) -> Option<GitOutput> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.args([
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.longpaths=true",
        "-c",
        "protocol.ext.allow=never",
    ])
    .args(args)
    .current_dir(cwd)
    .env_clear()
    .envs(sanitized_gate_environment())
    .env("LC_ALL", "C")
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .kill_on_drop(true);
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000);
    }
    let output = tokio::time::timeout(GIT_TIMEOUT, cmd.output())
        .await
        .ok()?
        .ok()?;
    Some(GitOutput {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
    })
}

/// A commit object for the current working tree (or HEAD when clean), without touching the
/// index, stash list, or files. `None` outside a git repository.
pub(super) async fn capture_gate_baseline(cwd: &Path) -> Option<String> {
    if let Some(stash) = git(cwd, &["stash", "create"]).await {
        let sha = stash.stdout.trim();
        if stash.code == Some(0) && !sha.is_empty() {
            return Some(sha.to_string());
        }
    }
    let head = git(cwd, &["rev-parse", "HEAD"]).await?;
    let sha = head.stdout.trim();
    (head.code == Some(0) && !sha.is_empty()).then(|| sha.to_string())
}

/// Tracked files that differ from the baseline, plus untracked files.
async fn changed_since_baseline(cwd: &Path, baseline: Option<&str>) -> Vec<String> {
    let Some(baseline) = baseline else {
        return Vec::new();
    };
    let diff_args = ["diff", "--name-only", baseline];
    let (tracked, untracked) = tokio::join!(
        git(cwd, &diff_args),
        git(cwd, &["ls-files", "--others", "--exclude-standard"]),
    );
    tracked
        .into_iter()
        .chain(untracked)
        .flat_map(|out| {
            out.stdout
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// `git status --porcelain` paths of the folder, for a continuation snapshot.
pub(super) async fn changed_files(cwd: &Path) -> Vec<String> {
    match git(cwd, &["status", "--porcelain"]).await {
        Some(out) if out.code == Some(0) => out
            .stdout
            .lines()
            .filter(|line| line.len() > 3)
            .map(|line| line[3..].trim().to_string())
            .collect(),
        _ => Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Gate process
// ---------------------------------------------------------------------------

/// Reads a pipe to the end, keeping at most `limit` bytes (TypeScript `outputMode: "truncate"`).
pub(crate) async fn read_limited<R: tokio::io::AsyncRead + Unpin>(
    pipe: R,
    limit: usize,
) -> Vec<u8> {
    read_watched(pipe, limit, None).await
}

/// [`read_limited`] that also hands everything it reads to `seen`.
pub(crate) async fn read_watched<R: tokio::io::AsyncRead + Unpin>(
    mut pipe: R,
    limit: usize,
    seen: Option<tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        match pipe.read(&mut buf).await {
            Ok(0) | Err(_) => return kept,
            Ok(n) => {
                if let Some(seen) = &seen {
                    let _ = seen.send(buf[..n].to_vec());
                }
                let room = limit.saturating_sub(kept.len());
                kept.extend_from_slice(&buf[..n.min(room)]);
            }
        }
    }
}

pub(crate) fn gate_command(cmd_text: &str) -> tokio::process::Command {
    #[cfg(windows)]
    {
        let shell = std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".to_string());
        let mut cmd = tokio::process::Command::new(shell);
        // `cmd /s /c "<command>"` strips exactly the outer quotes, so the command line reaches
        // cmd verbatim instead of through the C runtime's quoting rules.
        cmd.raw_arg(format!("/d /s /c \"{cmd_text}\""));
        cmd
    }
    #[cfg(not(windows))]
    {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        let mut cmd = tokio::process::Command::new(shell);
        // Not a login shell: `/etc/profile` may reset the PATH the server already read from the
        // user's own shell, and a gate such as `npm test` would fail as "not found".
        cmd.args(["-c", cmd_text]);
        // Its own process group, so a kill reaches every process the gate started.
        cmd.process_group(0);
        cmd
    }
}

/// Stops the gate's whole process tree.
pub(crate) fn kill_gate_tree(
    child: &mut tokio::process::Child,
    tree: &saint_providers::process_tree::ChildTree,
) {
    kill_group(child.id(), tree);
    let _ = child.start_kill();
}

/// Stops what `leader` started, also when it has ended itself.
fn kill_group(leader: Option<u32>, tree: &saint_providers::process_tree::ChildTree) {
    tree.kill();
    #[cfg(windows)]
    let _ = leader;
    #[cfg(not(windows))]
    if let Some(pid) = leader {
        // The child leads its own process group (see `gate_command`).
        let _ = std::process::Command::new("kill")
            .args(["-KILL", "--", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Runs the gate command once (TypeScript `runFlowGate`). `cancel` flips to `true` when the flow
/// is cancelled; the gate's process tree is killed and the result is marked `cancelled`.
pub(super) async fn run_flow_gate(
    gate: &Value,
    cwd: &Path,
    baseline: Option<&str>,
    cancel: &mut watch::Receiver<bool>,
) -> std::io::Result<FlowGateResult> {
    let cmd_text = gate["cmd"].as_str().unwrap_or_default();
    let timeout = Duration::from_millis(
        gate["timeoutMs"]
            .as_u64()
            .filter(|ms| *ms > 0)
            .unwrap_or(FLOW_GATE_DEFAULT_TIMEOUT_MS),
    );
    let started = Instant::now();
    let mut command = gate_command(cmd_text);
    command
        .current_dir(cwd)
        .env_clear()
        .envs(sanitized_gate_environment())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let (mut child, tree) = saint_providers::process_tree::spawn(&mut command)?;
    let leader = child.id();
    let stdout = child.stdout.take().map(|p| tokio::spawn(read_limited(p, GATE_OUTPUT_LIMIT_BYTES)));
    let stderr = child.stderr.take().map(|p| tokio::spawn(read_limited(p, GATE_OUTPUT_LIMIT_BYTES)));

    enum Ended {
        Exited(Option<std::process::ExitStatus>),
        TimedOut,
        Cancelled,
    }
    let already_cancelled = *cancel.borrow();
    let ended = if already_cancelled {
        Ended::Cancelled
    } else {
        tokio::select! {
            status = child.wait() => Ended::Exited(status.ok()),
            () = tokio::time::sleep(timeout) => Ended::TimedOut,
            Ok(()) = async { cancel.wait_for(|stop| *stop).await.map(|_| ()) } => Ended::Cancelled,
        }
    };
    let (status, timed_out, cancelled) = match ended {
        Ended::Exited(status) => (status, false, false),
        Ended::TimedOut | Ended::Cancelled => {
            kill_gate_tree(&mut child, &tree);
            let status = child.wait().await.ok();
            (
                status,
                matches!(ended, Ended::TimedOut),
                matches!(ended, Ended::Cancelled),
            )
        }
    };
    let killed = timed_out || cancelled;
    // What the gate left running keeps its output open: `npm run dev & curl localhost`.
    let mut left_open = false;
    if !killed {
        let open = |pipe: &Option<tokio::task::JoinHandle<Vec<u8>>>| {
            pipe.as_ref().is_some_and(|read| !read.is_finished())
        };
        let ended = Instant::now();
        left_open = loop {
            if !open(&stdout) && !open(&stderr) {
                break false;
            }
            if ended.elapsed() >= KILL_DRAIN_GRACE {
                break true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
    }
    if left_open {
        kill_group(leader, &tree);
    }
    let collect = |handle: Option<tokio::task::JoinHandle<Vec<u8>>>| async move {
        let Some(handle) = handle else {
            return String::new();
        };
        let abort = handle.abort_handle();
        // A grandchild outside the tree could keep the pipe open; do not wait on it forever.
        let bytes = match tokio::time::timeout(KILL_DRAIN_GRACE, handle).await {
            Ok(joined) => joined.unwrap_or_default(),
            Err(_) => {
                abort.abort();
                Vec::new()
            }
        };
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let (out, err) = tokio::join!(collect(stdout), collect(stderr));
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let exit_code = if killed {
        None
    } else {
        status.and_then(|s| s.code())
    };
    let globs: Vec<String> = gate["protectedPaths"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|g| g.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();
    let protected_edits = if cancelled {
        Vec::new()
    } else {
        match_protected_paths(&changed_since_baseline(cwd, baseline).await, &globs)
    };
    Ok(FlowGateResult {
        passed: !killed && exit_code == Some(0),
        exit_code,
        timed_out,
        cancelled,
        duration_ms,
        output: [out, err]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        protected_edits,
    })
}

// ---------------------------------------------------------------------------
// Gate runs per node
// ---------------------------------------------------------------------------

/// Gates in flight, keyed `flowId:nodeId`; the sender cancels that gate.
static GATES_IN_FLIGHT: LazyLock<std::sync::Mutex<HashMap<String, watch::Sender<bool>>>> =
    LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

fn gate_key(flow_id: &str, node_id: &str) -> String {
    format!("{flow_id}:{node_id}")
}

/// Kills the gate a node is running, if any. The node keeps its status; the cancelled run
/// changes nothing.
pub(super) fn cancel_gate(flow_id: &str, node_id: &str) {
    if let Ok(map) = GATES_IN_FLIGHT.lock() {
        if let Some(stop) = map.get(&gate_key(flow_id, node_id)) {
            let _ = stop.send(true);
        }
    }
}

#[cfg(test)]
pub(super) fn gate_in_flight(flow_id: &str, node_id: &str) -> bool {
    GATES_IN_FLIGHT
        .lock()
        .is_ok_and(|map| map.contains_key(&gate_key(flow_id, node_id)))
}

struct InFlight(String);

impl Drop for InFlight {
    fn drop(&mut self) {
        if let Ok(mut map) = GATES_IN_FLIGHT.lock() {
            map.remove(&self.0);
        }
    }
}

/// Where a flow's own worktree lives (TypeScript `flowWorktreePath`).
pub(super) fn flow_worktree_path(state: &AppState, flow_id: &str) -> PathBuf {
    state.config.worktrees_dir.join(format!("flow-{flow_id}"))
}

/// The folder a flow's steps work in: its own worktree once one exists, else the project's
/// workspace root.
pub(super) fn flow_cwd(state: &AppState, run: &Value) -> Option<PathBuf> {
    if let Some(flow_id) = run["id"].as_str() {
        let worktree = flow_worktree_path(state, flow_id);
        if worktree.is_dir() {
            return Some(worktree);
        }
    }
    flow_project_root(state, run)
}

/// The folder a flow's steps and gates run in, creating its worktree on first use (TypeScript
/// `projectCwd`): every flow works on its own `saint/flow-<id>` branch so a kill can freeze
/// it safely. A project that is not a git repository, or has no commit yet, falls back to the
/// project folder. Returns the folder and whether it is the flow's own worktree.
pub(super) async fn ensure_flow_cwd(state: &AppState, run: &Value) -> Option<(PathBuf, bool)> {
    let root = flow_project_root(state, run)?;
    let Some(flow_id) = run["id"].as_str() else {
        return Some((root, false));
    };
    let worktree = flow_worktree_path(state, flow_id);
    if worktree.is_dir() {
        return Some((worktree, true));
    }
    let branch = format!("saint/flow-{flow_id}");
    let target = worktree.clone();
    let source = root.clone();
    let created = tokio::task::spawn_blocking(move || {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).ok()?;
        }
        saint_git::git_create_detached_worktree(
            &source,
            &target.to_string_lossy(),
            "HEAD",
            Some(&branch),
            None,
        )
        .ok()
        .map(|_| target)
    })
    .await
    .ok()
    .flatten();
    match created {
        Some(path) if path.is_dir() => Some((path, true)),
        _ => Some((root, false)),
    }
}

fn flow_project_root(state: &AppState, run: &Value) -> Option<PathBuf> {
    let project_id = run["projectId"].as_str()?;
    let project = flow_db(state).ok()?.get_project_json(project_id).ok()??;
    let root = project["workspaceRoot"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let path = PathBuf::from(root);
    path.is_dir().then_some(path)
}

/// Starts the gate of a `gating` node in the background.
pub(super) fn spawn_gate(state: &Arc<AppState>, flow_id: &str, node_id: &str) {
    let (state, flow_id, node_id) = (state.clone(), flow_id.to_string(), node_id.to_string());
    tokio::spawn(async move {
        if let Err(err) = run_gate_for(&state, &flow_id, &node_id).await {
            tracing::warn!(error = %err.message, %flow_id, %node_id, "flow gate failed");
        }
    });
}

/// Runs a `gating` node's gate outside the flow lock (it can take minutes), then applies the
/// result (TypeScript `runGateFor`).
pub(super) async fn run_gate_for(
    state: &Arc<AppState>,
    flow_id: &str,
    node_id: &str,
) -> Result<(), RpcError> {
    let key = gate_key(flow_id, node_id);
    let (stop_tx, mut stop_rx) = watch::channel(false);
    {
        let mut map = GATES_IN_FLIGHT
            .lock()
            .map_err(|_| RpcError::new("Gate registry lock poisoned"))?;
        if map.contains_key(&key) {
            return Ok(());
        }
        map.insert(key.clone(), stop_tx);
    }
    let _in_flight = InFlight(key);

    let fs = load_flow(state, flow_id)?;
    let node = fs.require_node(node_id)?.clone();
    let gate = fs.spec_node(node_id)["gate"].clone();
    if !gate.is_object() {
        return Ok(());
    }
    let gate_id = gate["id"].as_str().unwrap_or("gate").to_string();
    let baseline = node["baselineRef"].as_str().map(ToString::to_string);
    let cwd = flow_cwd(state, &fs.run);
    let first = match &cwd {
        Some(cwd) => run_flow_gate(&gate, cwd, baseline.as_deref(), &mut stop_rx)
            .await
            .unwrap_or_else(|e| failed_gate(format!("Saint could not run the gate: {e}"))),
        None => failed_gate("Saint could not find the project folder to run the gate in.".into()),
    };
    if first.cancelled {
        return Ok(());
    }
    // Saint re-runs a share of passes: a pass that does not repeat is not trusted.
    let mut result = first.clone();
    if let Some(cwd) = cwd
        .as_ref()
        .filter(|_| should_resample_gate(&gate, first.passed, rand::random::<f64>()))
    {
        let resample = run_flow_gate(&gate, cwd, baseline.as_deref(), &mut stop_rx)
            .await
            .unwrap_or_else(|e| failed_gate(format!("Saint could not re-run the gate: {e}")));
        if resample.cancelled {
            return Ok(());
        }
        record_ledger(
            state,
            "gate.resampled",
            FLOW_ACTOR,
            Some(flow_id),
            Some(node_id),
            json!({ "gate": gate_id, "passed": resample.passed, "exitCode": resample.exit_code }),
        );
        if !resample.passed {
            result = FlowGateResult {
                protected_edits: first.protected_edits.clone(),
                output: format!(
                    "The gate passed, then failed when Saint ran it again (flaky or gamed):\n{}",
                    resample.output
                ),
                ..resample
            };
        }
    }
    let content = if result.output.is_empty() {
        "(no output)"
    } else {
        result.output.as_str()
    };
    let evidence = flow_db(state)?
        .put_ledger_handle(
            "ev",
            content,
            "text/plain",
            &format!("gate:{gate_id}"),
            "internal",
            "saint",
        )
        .map_err(|e| RpcError::new(format!("Could not store the gate evidence. {e}")))?;
    let outcome = json!({
        "gateId": gate_id,
        "passed": result.passed,
        "exitCode": result.exit_code,
        "timedOut": result.timed_out,
        "durationMs": result.duration_ms,
        "evidence": evidence,
        "protectedEdits": result.protected_edits,
        "finishedAt": now_iso(),
    });

    let _guard = FLOW_MUTATIONS.lock().await;
    let fresh = load_flow(state, flow_id)?;
    let Some(current) = fresh.node(node_id).cloned() else {
        return Ok(());
    };
    // Cancelled or approved while the gate ran: keep the evidence, change nothing.
    if current["status"].as_str() != Some("gating") {
        return Ok(());
    }
    record_ledger(
        state,
        "gate.finished",
        FLOW_ACTOR,
        Some(flow_id),
        Some(node_id),
        outcome.clone(),
    );
    let spec = fresh.spec_node(node_id);
    let decision = decide_node_after_gate(
        spec["mode"].as_str(),
        current["attempts"]
            .as_u64()
            .unwrap_or(0)
            .saturating_sub(current["refixBase"].as_u64().unwrap_or(0)),
        spec["maxRefix"].as_u64(),
        result.passed,
        &result.protected_edits,
        summarize_gate_failure(
            gate["cmd"].as_str().unwrap_or_default(),
            result.exit_code,
            result.timed_out,
            &result.output,
            &evidence,
        ),
    );
    let refixing = matches!(decision, NodeDecision::Refix { .. });
    apply_flow_node_decision(
        state,
        flow_id,
        node_id,
        decision,
        json!({ "lastGate": outcome }),
    )
    .await?;
    tick_flow(state, flow_id).await?;
    if refixing {
        // The refix turn runs on the same thread; follow it like any running step.
        if let Some(thread_id) = current["threadId"].as_str() {
            let (s, f, n, t) = (
                state.clone(),
                flow_id.to_string(),
                node_id.to_string(),
                thread_id.to_string(),
            );
            tokio::spawn(async move { super::watch_flow_node(s, f, n, t).await });
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Fork & Continue snapshot (TypeScript `orchestration/forkContinue.ts`)
// ---------------------------------------------------------------------------

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let kept: String = text.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", kept.trim_end())
}

/// The snapshot a clean session of a step starts from: goal, latest request, where it stood,
/// changed files, and ledger handles, instead of the whole transcript. A snapshot of a snapshot
/// carries the earlier goal verbatim. No model-written summary: this server has no text
/// generation service for it.
pub(super) fn build_fork_snapshot(
    title: &str,
    reason: &str,
    messages: &[Value],
    changed_files: &[String],
) -> String {
    let marker = crate::provider_runtime::FORK_CONTINUE_MARKER;
    let role_text = |m: &Value| {
        (
            m["role"].as_str().unwrap_or_default().to_string(),
            m["text"].as_str().unwrap_or_default().to_string(),
        )
    };
    let all: Vec<(String, String)> = messages.iter().map(role_text).collect();
    let carried_goal = all
        .iter()
        .find(|(role, _)| role == "user")
        .filter(|(_, text)| text.starts_with(marker))
        .and_then(|(_, text)| {
            text.lines()
                .find_map(|line| line.strip_prefix("Goal: ").map(ToString::to_string))
        });
    let own: Vec<&(String, String)> = all
        .iter()
        .filter(|(role, text)| !(role == "user" && text.starts_with(marker)))
        .collect();
    let users: Vec<&&(String, String)> = own.iter().filter(|(role, _)| role == "user").collect();
    let last_assistant = own.iter().rev().find(|(role, _)| role == "assistant");
    let goal = carried_goal.unwrap_or_else(|| {
        let first = users.first().map_or(title, |(_, text)| text.as_str());
        clip(&first.split_whitespace().collect::<Vec<_>>().join(" "), 600)
    });
    let handle_re = regex::Regex::new(r"[a-z]{1,8}:[0-9a-f]{12}").expect("handle pattern compiles");
    let mut handles: Vec<String> = Vec::new();
    for (_, text) in &all {
        for m in handle_re.find_iter(text) {
            if handles.len() < 32 && !handles.iter().any(|h| h == m.as_str()) {
                handles.push(m.as_str().to_string());
            }
        }
    }
    let mut sections = vec![
        format!(
            "{marker}: a fresh session continuing \"{title}\" ({reason}). The earlier transcript is not loaded; this snapshot is what carried over. Check the working tree before relying on it."
        ),
        format!("Goal: {goal}"),
    ];
    if users.len() > 1 {
        if let Some((_, latest)) = users.last() {
            sections.push(format!("Latest request:\n{}", clip(latest, 2_000)));
        }
    }
    if let Some((_, text)) = last_assistant {
        sections.push(format!(
            "Where it stood (last reply, trimmed):\n{}",
            clip(text, 2_000)
        ));
    }
    sections.push(format!(
        "Changed files:\n{}",
        if changed_files.is_empty() {
            "(none)".to_string()
        } else {
            changed_files
                .iter()
                .take(80)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        }
    ));
    if !handles.is_empty() {
        sections.push(format!(
            "Saint handles (read with saint_get): {}",
            handles.join(" ")
        ));
    }
    sections.push("Continue the work from here.".to_string());
    sections.join("\n\n")
}

/// Snapshot of a step's thread for a continuation session.
pub(super) async fn snapshot_thread(
    state: &AppState,
    run: &Value,
    thread_id: &str,
    reason: &str,
) -> Result<String, RpcError> {
    let (thread, messages) = {
        let db = flow_db(state)?;
        let thread = db
            .get_thread_json(thread_id)
            .map_err(|e| RpcError::new(e.to_string()))?
            .ok_or_else(|| {
                RpcError::new("Could not snapshot the step's session. Thread not found.")
            })?;
        let messages = db
            .list_thread_messages_json(thread_id)
            .map_err(|e| RpcError::new(e.to_string()))?;
        (thread, messages)
    };
    let cwd = thread["worktreePath"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| flow_cwd(state, run));
    let changed = match cwd {
        Some(cwd) => changed_files(&cwd).await,
        None => Vec::new(),
    };
    Ok(build_fork_snapshot(
        thread["title"].as_str().unwrap_or("Flow step"),
        reason,
        &messages,
        &changed,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn a_gate_that_leaves_a_process_behind_still_ends() {
        let folder = crate::rpc::Scratch::create("gate test").unwrap();
        let (_stop, mut cancel) = watch::channel(false);
        let gate = json!({ "cmd": "sleep 60 & echo checked" });
        let started = Instant::now();
        let result = run_flow_gate(&gate, &folder.0, None, &mut cancel).await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(20));
        assert!(result.passed);
        assert_eq!(result.output.trim(), "checked");
    }

    #[test]
    fn protected_paths_and_failure_summary_match_typescript() {
        let changed: Vec<String> = [
            "flows/a.yaml",
            "src/x.rs",
            "tests/unit/a.test.ts",
            "tests/b.ts",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
        assert_eq!(
            match_protected_paths(&changed, &["tests/*.ts".to_string()]),
            vec!["flows/a.yaml".to_string(), "tests/b.ts".to_string()]
        );
        assert_eq!(
            match_protected_paths(&changed, &["tests/**".to_string()]),
            vec![
                "flows/a.yaml".to_string(),
                "tests/unit/a.test.ts".to_string(),
                "tests/b.ts".to_string()
            ]
        );
        assert!(protected_path_pattern("a.b").is_match("a.b"));
        assert!(!protected_path_pattern("a.b").is_match("axb"));

        assert!(should_resample_gate(&json!({}), true, 0.05));
        assert!(!should_resample_gate(&json!({}), true, 0.5));
        assert!(!should_resample_gate(
            &json!({ "resampleRate": 0 }),
            true,
            0.0
        ));
        assert!(!should_resample_gate(&json!({}), false, 0.0));

        assert_eq!(
            summarize_gate_failure("npm test", Some(1), false, "a\nb\n", "ev:0123456789ab"),
            "Gate `npm test` exited 1. Last 2 of 2 lines (full log: ev:0123456789ab):\n```\na\nb\n```"
        );
        assert!(
            summarize_gate_failure("x", None, true, "", "ev:0123456789ab")
                .starts_with("Gate `x` timed out. Last 1 of 1 lines")
        );

        let edits = vec!["tests/a.ts".to_string()];
        assert_eq!(
            decide_node_after_gate(Some("auto_refix"), 1, None, true, &edits, String::new()),
            NodeDecision::NeedsYou {
                reason: "Edited protected files: tests/a.ts. Review the test diff.".into(),
                counts_as_failure: false
            }
        );
        assert_eq!(
            decide_node_after_gate(Some("gate_hold"), 1, None, true, &[], String::new()),
            NodeDecision::NeedsYou {
                reason: "Gate passed; waiting for review.".into(),
                counts_as_failure: false
            }
        );
        assert_eq!(
            decide_node_after_gate(None, 1, None, true, &[], String::new()),
            NodeDecision::Settle
        );
        assert_eq!(
            decide_node_after_gate(Some("auto_refix"), 2, Some(3), false, &[], "s".into()),
            NodeDecision::Refix {
                failure: "s".into()
            }
        );
        assert_eq!(
            decide_node_after_gate(Some("autopilot"), 4, Some(3), false, &[], "s".into()),
            NodeDecision::NeedsYou {
                reason: "Gate still failing after 4 attempts.".into(),
                counts_as_failure: true
            }
        );
        assert_eq!(
            decide_node_after_gate(None, 1, None, false, &[], "s".into()),
            NodeDecision::NeedsYou {
                reason: "Gate failed.".into(),
                counts_as_failure: true
            }
        );
    }

    #[test]
    fn fork_snapshot_carries_goal_latest_request_and_handles() {
        let messages = vec![
            json!({ "role": "user", "text": "Fix   the\nbug" }),
            json!({ "role": "assistant", "text": "Working; see ev:0123456789ab" }),
            json!({ "role": "user", "text": "Also add a test" }),
            json!({ "role": "assistant", "text": "Done" }),
        ];
        let snap = build_fork_snapshot("Flow · Builder", "asked by the user", &messages, &[]);
        assert!(snap.starts_with("Saint Fork & Continue: a fresh session continuing \"Flow · Builder\" (asked by the user)."));
        assert!(snap.contains("\n\nGoal: Fix the bug\n\n"));
        assert!(snap.contains("Latest request:\nAlso add a test"));
        assert!(snap.contains("Where it stood (last reply, trimmed):\nDone"));
        assert!(snap.contains("Changed files:\n(none)"));
        assert!(snap.contains("Saint handles (read with saint_get): ev:0123456789ab"));
        // A snapshot of a snapshot keeps the original goal.
        let again = build_fork_snapshot(
            "Flow · Builder",
            "asked by the user",
            &[json!({ "role": "user", "text": snap })],
            &["src/a.rs".to_string()],
        );
        assert!(again.contains("\n\nGoal: Fix the bug\n\n"));
        assert!(again.contains("Changed files:\nsrc/a.rs"));
    }
}
