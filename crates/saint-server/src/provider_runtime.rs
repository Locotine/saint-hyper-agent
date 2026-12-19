//! Native Rust provider session runtime:
//! - Per-thread turn queue, live steering, interactive approval & user-input broker
//! - Shared ACP stdio JSON-RPC runner (`antigravity`, `cursor`, `devin`, `droid`, `grok`, `omp`)
//! - Codex `app-server` JSON-RPC stdio client (live streaming, `turn/steer`, `turn/interrupt`,
//!   approvals, user-input, and `account/rateLimits/read`)
//! - Claude process environment sanitization (`claudeProcessEnv.ts` parity)
//! - Non-destructive git turn checkpoints (`refs/saint/checkpoints/<thread>/<n>`)
//! - Fork/Handoff bootstrap context & local CLI project import discovery

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use base64::Engine as _;
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::{mpsc, oneshot, Mutex},
};
use uuid::Uuid;

use crate::AppState;

// ---------------------------------------------------------------------------
// Per-Thread Turn Queue, Steer & Interactive Approval/User-Input Runtime
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct QueuedTurnItem {
    pub command_id: Option<String>,
    pub message_id: String,
    pub turn_id: String,
    pub model_selection: Value,
    pub runtime_mode: String,
    pub interaction_mode: String,
    pub prompt: String,
    pub image_attachments: Vec<(PathBuf, String)>,
    pub all_attachment_paths: Vec<PathBuf>,
    pub cwd: Option<String>,
}

pub struct ActiveTurnControl {
    pub turn_id: String,
    pub cancel_tx: Option<oneshot::Sender<()>>,
    pub steer_tx: Option<mpsc::UnboundedSender<String>>,
}

#[derive(Default)]
pub struct ThreadTurnRuntime {
    active_turns: Mutex<HashMap<String, ActiveTurnControl>>,
    queued_turns: Mutex<HashMap<String, VecDeque<QueuedTurnItem>>>,
    pending_approvals: Mutex<HashMap<String, HashMap<String, oneshot::Sender<String>>>>,
    pending_user_inputs: Mutex<HashMap<String, HashMap<String, oneshot::Sender<Value>>>>,
}

/// Result of offering a steer message to the active turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SteerAttempt {
    /// Written to the live turn; the provider applies it without a restart.
    Delivered,
    /// The turn finished answering and is shutting down; queue the message behind it.
    TurnClosing,
    /// The active turn cannot take live input.
    Unsupported,
}

impl ThreadTurnRuntime {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn has_active_turn(&self, thread_id: &str) -> bool {
        self.active_turns.lock().await.contains_key(thread_id)
    }

    pub async fn active_turn_id(&self, thread_id: &str) -> Option<String> {
        self.active_turns
            .lock()
            .await
            .get(thread_id)
            .map(|turn| turn.turn_id.clone())
    }

    pub async fn register_active_turn(
        &self,
        thread_id: &str,
        turn_id: &str,
        cancel_tx: oneshot::Sender<()>,
        steer_tx: Option<mpsc::UnboundedSender<String>>,
    ) {
        let mut guard = self.active_turns.lock().await;
        if let Some(mut prev) = guard.insert(
            thread_id.to_string(),
            ActiveTurnControl {
                turn_id: turn_id.to_string(),
                cancel_tx: Some(cancel_tx),
                steer_tx,
            },
        ) {
            if let Some(tx) = prev.cancel_tx.take() {
                let _ = tx.send(());
            }
        }
    }

    pub async fn has_queued_turns(&self, thread_id: &str) -> bool {
        self.queued_turns
            .lock()
            .await
            .get(thread_id)
            .is_some_and(|d| !d.is_empty())
    }

    pub async fn set_steer_sender(
        &self,
        thread_id: &str,
        turn_id: &str,
        steer_tx: mpsc::UnboundedSender<String>,
    ) {
        let mut guard = self.active_turns.lock().await;
        if let Some(ctrl) = guard.get_mut(thread_id) {
            if ctrl.turn_id == turn_id {
                ctrl.steer_tx = Some(steer_tx);
            }
        }
    }

    pub async fn try_steer_active_turn(&self, thread_id: &str, text: &str) -> SteerAttempt {
        let guard = self.active_turns.lock().await;
        match guard.get(thread_id).and_then(|ctrl| ctrl.steer_tx.as_ref()) {
            Some(tx) if tx.send(text.to_string()).is_ok() => SteerAttempt::Delivered,
            // The turn already produced its final answer and closed its input.
            Some(_) => SteerAttempt::TurnClosing,
            None => SteerAttempt::Unsupported,
        }
    }

    pub async fn finish_active_turn(&self, thread_id: &str, turn_id: &str) {
        let mut guard = self.active_turns.lock().await;
        if guard.get(thread_id).is_some_and(|c| c.turn_id == turn_id) {
            guard.remove(thread_id);
        }
        // Fail-safe: clear any dangling pending approvals/user-inputs for this thread.
        self.pending_approvals.lock().await.remove(thread_id);
        self.pending_user_inputs.lock().await.remove(thread_id);
    }

    pub async fn cancel_active_turn(&self, thread_id: &str) -> bool {
        self.cancel_matching_turn(thread_id, None).await
    }

    pub async fn cancel_matching_turn(&self, thread_id: &str, expected: Option<&str>) -> bool {
        let mut guard = self.active_turns.lock().await;
        if let Some(id) = expected {
            if guard.get(thread_id).map(|turn| turn.turn_id.as_str()) != Some(id) {
                return false;
            }
        }
        let removed = guard.remove(thread_id);
        drop(guard);
        // Resolve any waiting approvals/inputs as cancelled so tasks unblock immediately.
        if let Some(map) = self.pending_approvals.lock().await.remove(thread_id) {
            for (_, tx) in map {
                let _ = tx.send("cancel".to_string());
            }
        }
        self.pending_user_inputs.lock().await.remove(thread_id);
        if let Some(mut ctrl) = removed {
            if let Some(tx) = ctrl.cancel_tx.take() {
                let _ = tx.send(());
            }
            true
        } else {
            false
        }
    }

    pub async fn enqueue_turn(&self, thread_id: &str, item: QueuedTurnItem) -> usize {
        let mut q = self.queued_turns.lock().await;
        let deque = q.entry(thread_id.to_string()).or_default();
        deque.push_back(item);
        deque.len()
    }

    pub async fn pop_next_queued_turn(&self, thread_id: &str) -> Option<QueuedTurnItem> {
        let mut q = self.queued_turns.lock().await;
        let item = q.get_mut(thread_id).and_then(VecDeque::pop_front);
        if q.get(thread_id).is_some_and(VecDeque::is_empty) {
            q.remove(thread_id);
        }
        item
    }

    pub async fn remove_queued_message(&self, thread_id: &str, message_id: &str) {
        let mut q = self.queued_turns.lock().await;
        if let Some(items) = q.get_mut(thread_id) {
            items.retain(|item| item.message_id != message_id);
            if items.is_empty() {
                q.remove(thread_id);
            }
        }
    }

    pub async fn clear_queued_turns(&self, thread_id: &str) {
        self.queued_turns.lock().await.remove(thread_id);
    }

    pub async fn register_pending_approval(
        &self,
        state: &AppState,
        thread_id: &str,
        request_id: &str,
    ) -> oneshot::Receiver<String> {
        let (tx, rx) = oneshot::channel();
        let (a_count, u_count) = {
            let mut approvals = self.pending_approvals.lock().await;
            approvals
                .entry(thread_id.to_string())
                .or_default()
                .insert(request_id.to_string(), tx);
            let ac = approvals.get(thread_id).map_or(0, HashMap::len) as i64;
            let uc = self
                .pending_user_inputs
                .lock()
                .await
                .get(thread_id)
                .map_or(0, HashMap::len) as i64;
            (ac, uc)
        };
        if let Some(db) = &state.db {
            if let Ok(guard) = db.lock() {
                let _ = guard.update_thread_pending_counts(thread_id, a_count, u_count);
            }
        }
        rx
    }

    pub async fn resolve_pending_approval(
        &self,
        state: &AppState,
        thread_id: &str,
        request_id: &str,
        decision: &str,
    ) -> bool {
        let (tx_opt, a_count, u_count) = {
            let mut approvals = self.pending_approvals.lock().await;
            let tx_opt = approvals
                .get_mut(thread_id)
                .and_then(|m| m.remove(request_id));
            if approvals.get(thread_id).is_some_and(HashMap::is_empty) {
                approvals.remove(thread_id);
            }
            let ac = approvals.get(thread_id).map_or(0, HashMap::len) as i64;
            let uc = self
                .pending_user_inputs
                .lock()
                .await
                .get(thread_id)
                .map_or(0, HashMap::len) as i64;
            (tx_opt, ac, uc)
        };
        if let Some(db) = &state.db {
            if let Ok(guard) = db.lock() {
                let _ = guard.update_thread_pending_counts(thread_id, a_count, u_count);
            }
        }
        if let Some(tx) = tx_opt {
            tx.send(decision.to_string()).is_ok()
        } else {
            false
        }
    }

    pub async fn register_pending_user_input(
        &self,
        state: &AppState,
        thread_id: &str,
        request_id: &str,
    ) -> oneshot::Receiver<Value> {
        let (tx, rx) = oneshot::channel();
        let (a_count, u_count) = {
            let mut inputs = self.pending_user_inputs.lock().await;
            inputs
                .entry(thread_id.to_string())
                .or_default()
                .insert(request_id.to_string(), tx);
            let uc = inputs.get(thread_id).map_or(0, HashMap::len) as i64;
            let ac = self
                .pending_approvals
                .lock()
                .await
                .get(thread_id)
                .map_or(0, HashMap::len) as i64;
            (ac, uc)
        };
        if let Some(db) = &state.db {
            if let Ok(guard) = db.lock() {
                let _ = guard.update_thread_pending_counts(thread_id, a_count, u_count);
            }
        }
        rx
    }

    pub async fn resolve_pending_user_input(
        &self,
        state: &AppState,
        thread_id: &str,
        request_id: &str,
        answers: Value,
    ) -> bool {
        let (tx_opt, a_count, u_count) = {
            let mut inputs = self.pending_user_inputs.lock().await;
            let tx_opt = inputs.get_mut(thread_id).and_then(|m| m.remove(request_id));
            if inputs.get(thread_id).is_some_and(HashMap::is_empty) {
                inputs.remove(thread_id);
            }
            let uc = inputs.get(thread_id).map_or(0, HashMap::len) as i64;
            let ac = self
                .pending_approvals
                .lock()
                .await
                .get(thread_id)
                .map_or(0, HashMap::len) as i64;
            (tx_opt, ac, uc)
        };
        if let Some(db) = &state.db {
            if let Ok(guard) = db.lock() {
                let _ = guard.update_thread_pending_counts(thread_id, a_count, u_count);
            }
        }
        if let Some(tx) = tx_opt {
            tx.send(answers).is_ok()
        } else {
            false
        }
    }
}

// ---------------------------------------------------------------------------
// Claude Process Environment Sanitization (`claudeProcessEnv.ts` parity)
// ---------------------------------------------------------------------------

const CLAUDE_DIRECT_CREDENTIAL_ENV_KEYS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
];

const CLAUDE_EXTERNAL_AUTH_ENV_KEYS: &[&str] = &[
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_FOUNDRY_API_KEY",
    "ANTHROPIC_FOUNDRY_BASE_URL",
    "ANTHROPIC_FOUNDRY_RESOURCE",
];

pub fn has_usable_claude_cli_credentials(
    home_dir: &Path,
    config_dir_override: Option<&Path>,
) -> bool {
    let mut candidates = Vec::new();
    if let Some(dir) = config_dir_override {
        candidates.push(dir.join(".credentials.json"));
    }
    if let Ok(env_cfg) = std::env::var("CLAUDE_CONFIG_DIR") {
        let trimmed = env_cfg.trim();
        if !trimmed.is_empty() {
            candidates.push(PathBuf::from(trimmed).join(".credentials.json"));
        }
    }
    candidates.push(home_dir.join(".claude").join(".credentials.json"));
    let now_ms = chrono::Utc::now().timestamp_millis();

    for path in candidates {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(oauth) = val.get("claudeAiOauth").and_then(Value::as_object) else {
            continue;
        };
        let access = oauth
            .get("accessToken")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let refresh = oauth
            .get("refreshToken")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if access.is_none() && refresh.is_none() {
            continue;
        }
        let expires_at = oauth.get("expiresAt").and_then(Value::as_i64);
        if expires_at.is_none() || expires_at.is_some_and(|e| e > now_ms) || refresh.is_some() {
            return true;
        }
    }
    false
}

/// Applies `claudeProcessEnv.ts` rules to a `Command`:
/// - Drops stale `ANTHROPIC_API_KEY` / `ANTHROPIC_AUTH_TOKEN` / `CLAUDE_CODE_OAUTH_TOKEN`
///   when valid local `.credentials.json` OAuth exists and no external auth env is set,
///   unless explicitly preserved via instance `environment`.
/// - Enforces authoritative `CLAUDE_CODE_ARTIFACT` setting.
pub fn apply_claude_process_env(
    cmd: &mut Command,
    home_dir: &Path,
    config_dir_override: Option<&Path>,
    instance_env: Option<&serde_json::Map<String, Value>>,
    enable_artifacts: bool,
) {
    let external_auth = CLAUDE_EXTERNAL_AUTH_ENV_KEYS.iter().any(|k| {
        std::env::var(k).ok().is_some_and(|v| !v.trim().is_empty())
            || instance_env
                .and_then(|m| m.get(*k))
                .and_then(Value::as_str)
                .is_some_and(|v| !v.trim().is_empty())
    });

    if !external_auth && has_usable_claude_cli_credentials(home_dir, config_dir_override) {
        for key in CLAUDE_DIRECT_CREDENTIAL_ENV_KEYS {
            let preserved = instance_env
                .and_then(|m| m.get(*key))
                .and_then(Value::as_str)
                .is_some_and(|v| !v.trim().is_empty());
            if !preserved {
                cmd.env_remove(key);
            }
        }
    }

    if enable_artifacts {
        cmd.env("CLAUDE_CODE_ARTIFACT", "1");
    } else {
        cmd.env_remove("CLAUDE_CODE_ARTIFACT");
    }
}

// ---------------------------------------------------------------------------
// Fork / Handoff Bootstrap Context & Prompt Enrichment
// ---------------------------------------------------------------------------

pub const FORK_CONTINUE_MARKER: &str = "Saint Fork & Continue";

fn clip_str(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_string();
    }
    let truncated: String = chars[..max_chars.saturating_sub(1)].iter().collect();
    format!("{}…", truncated.trim_end())
}

pub fn build_handoff_bootstrap_context(
    title: &str,
    reason: &str,
    messages: &[Value],
) -> Option<String> {
    let relevant: Vec<(&str, &str)> = messages
        .iter()
        .filter_map(|m| {
            let role = m.get("role").and_then(Value::as_str)?;
            let text = m.get("text").and_then(Value::as_str)?.trim();
            if text.is_empty() || !matches!(role, "user" | "assistant") {
                return None;
            }
            Some((role, text))
        })
        .collect();
    if relevant.is_empty() {
        return None;
    }

    let mut sections: Vec<String> = Vec::new();
    sections.push(format!(
        "{FORK_CONTINUE_MARKER}: continuing thread \"{title}\" ({reason}). Prior session history follows for context:"
    ));
    let tail_start = relevant.len().saturating_sub(12);
    for (role, text) in &relevant[tail_start..] {
        let label = if *role == "user" { "User" } else { "Assistant" };
        sections.push(format!("[{label}]\n{}", clip_str(text, 2_000)));
    }
    Some(sections.join("\n\n"))
}

pub fn enrich_prompt_with_skills_mentions_and_mode(
    base_prompt: &str,
    skills: &[Value],
    mentions: &[Value],
    interaction_mode: &str,
    cwd: Option<&str>,
) -> String {
    let mut parts: Vec<String> = Vec::new();

    // Inject skill references/contents when explicitly attached.
    if !skills.is_empty() {
        let mut skill_blocks: Vec<String> = Vec::new();
        for skill in skills {
            let name = skill
                .get("name")
                .or_else(|| skill.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("skill");
            let path_opt = skill.get("path").and_then(Value::as_str);
            let inline = skill
                .get("content")
                .or_else(|| skill.get("instructions"))
                .and_then(Value::as_str);
            if let Some(body) = inline.filter(|s| !s.trim().is_empty()) {
                skill_blocks.push(format!("<skill name=\"{name}\">\n{body}\n</skill>"));
            } else if let Some(p) = path_opt {
                if let Ok(body) = std::fs::read_to_string(p) {
                    skill_blocks.push(format!(
                        "<skill name=\"{name}\" path=\"{p}\">\n{}\n</skill>",
                        clip_str(&body, 16_000)
                    ));
                } else {
                    skill_blocks.push(format!("<skill name=\"{name}\" path=\"{p}\" />"));
                }
            } else {
                skill_blocks.push(format!("<skill name=\"{name}\" />"));
            }
        }
        if !skill_blocks.is_empty() {
            parts.push(skill_blocks.join("\n"));
        }
    }

    // Inject @mentions (file, thread, connector, etc.).
    if !mentions.is_empty() {
        let mut mention_lines: Vec<String> = Vec::new();
        for m in mentions {
            let kind = m
                .get("kind")
                .or_else(|| m.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("reference");
            let label = m
                .get("label")
                .or_else(|| m.get("name"))
                .or_else(|| m.get("path"))
                .or_else(|| m.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let path = m.get("path").and_then(Value::as_str);
            if let Some(p) = path {
                let resolved = cwd
                    .map(|c| Path::new(c).join(p))
                    .filter(|cand| cand.exists())
                    .map(|cand| cand.display().to_string())
                    .unwrap_or_else(|| p.to_string());
                mention_lines.push(format!("- [{kind}] {label} ({resolved})"));
            } else if !label.is_empty() {
                mention_lines.push(format!("- [{kind}] {label}"));
            }
        }
        if !mention_lines.is_empty() {
            parts.push(format!(
                "<mentions>\n{}\n</mentions>",
                mention_lines.join("\n")
            ));
        }
    }

    if interaction_mode == "debug" {
        parts.push(
            "<mode>debug: Focus on root-cause diagnosis, reproduce/verify claims with evidence before patching, and report concrete findings.</mode>".to_string(),
        );
    }

    if !base_prompt.is_empty() {
        parts.push(base_prompt.to_string());
    }

    parts.join("\n\n")
}

// ---------------------------------------------------------------------------
// Non-Destructive Git Turn Checkpoints (`refs/saint/checkpoints/<thread>/<n>`)
// ---------------------------------------------------------------------------

fn git_cmd_no_window(cwd: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new("git");
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

fn sanitize_ref_segment(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub fn capture_git_checkpoint(
    cwd: &Path,
    thread_id: &str,
    turn_count: i64,
    label: &str,
) -> Option<(String, Vec<Value>)> {
    if !cwd.is_dir() {
        return None;
    }
    let inside = git_cmd_no_window(cwd)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .ok()?;
    if !inside.status.success() {
        return None;
    }

    let tmp_index = std::env::temp_dir().join(format!("saint-ckpt-idx-{}", Uuid::new_v4()));
    let head_sha = git_cmd_no_window(cwd)
        .args(["rev-parse", "--verify", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());

    if let Some(ref head) = head_sha {
        let _ = git_cmd_no_window(cwd)
            .env("GIT_INDEX_FILE", &tmp_index)
            .args(["read-tree", head])
            .output();
    }
    let _ = git_cmd_no_window(cwd)
        .env("GIT_INDEX_FILE", &tmp_index)
        .args(["add", "-A"])
        .output();

    let tree_out = git_cmd_no_window(cwd)
        .env("GIT_INDEX_FILE", &tmp_index)
        .args(["write-tree"])
        .output()
        .ok();
    let _ = std::fs::remove_file(&tmp_index);
    let tree_sha = tree_out
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())?;

    let mut commit_cmd = git_cmd_no_window(cwd);
    commit_cmd
        .env("GIT_AUTHOR_NAME", "Saint Checkpoint")
        .env("GIT_AUTHOR_EMAIL", "checkpoint@saint.local")
        .env("GIT_COMMITTER_NAME", "Saint Checkpoint")
        .env("GIT_COMMITTER_EMAIL", "checkpoint@saint.local")
        .args(["commit-tree", &tree_sha]);
    if let Some(ref head) = head_sha {
        commit_cmd.args(["-p", head]);
    }
    commit_cmd.args(["-m", &format!("saint checkpoint {label} turn {turn_count}")]);
    let commit_out = commit_cmd.output().ok()?;
    if !commit_out.status.success() {
        return None;
    }
    let commit_sha = String::from_utf8_lossy(&commit_out.stdout)
        .trim()
        .to_string();
    if commit_sha.is_empty() {
        return None;
    }

    let safe_tid = sanitize_ref_segment(thread_id);
    let ref_name = format!("refs/saint/checkpoints/{safe_tid}/{turn_count}");
    let upd = git_cmd_no_window(cwd)
        .args(["update-ref", &ref_name, &commit_sha])
        .output()
        .ok()?;
    if !upd.status.success() {
        return None;
    }

    // Collect changed file summary relative to HEAD (or previous checkpoint).
    let prev_ref = if turn_count > 1 {
        format!("refs/saint/checkpoints/{safe_tid}/{}", turn_count - 1)
    } else {
        head_sha.unwrap_or_else(|| "4b825dc642cb6eb9a060e54bf8d69288fbee4904".to_string())
    };
    let numstat = git_cmd_no_window(cwd)
        .args(["diff", "--numstat", &prev_ref, &ref_name])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    let files: Vec<Value> = numstat
        .lines()
        .filter_map(|line| {
            let mut cols = line.splitn(3, '\t');
            let add = cols.next()?.parse::<i64>().unwrap_or(0);
            let del = cols.next()?.parse::<i64>().unwrap_or(0);
            let path = cols.next()?.trim();
            if path.is_empty() {
                return None;
            }
            Some(json!({
                "path": path,
                "kind": "modified",
                "additions": add,
                "deletions": del,
            }))
        })
        .collect();

    Some((ref_name, files))
}

pub fn diff_git_checkpoints(cwd: &Path, from_ref: &str, to_ref: &str) -> Option<String> {
    let out = git_cmd_no_window(cwd)
        .args(["diff", "--no-color", from_ref, to_ref])
        .output()
        .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        None
    }
}

pub fn revert_git_checkpoint(cwd: &Path, checkpoint_ref: &str) -> Result<(), String> {
    let verify = git_cmd_no_window(cwd)
        .args(["rev-parse", "--verify", checkpoint_ref])
        .output()
        .map_err(|e| format!("Failed to inspect checkpoint ref: {e}"))?;
    if !verify.status.success() {
        return Err(format!(
            "Checkpoint ref '{checkpoint_ref}' does not exist in repository."
        ));
    }
    let checkout = git_cmd_no_window(cwd)
        .args(["checkout", checkpoint_ref, "--", "."])
        .output()
        .map_err(|e| format!("Failed to restore checkpoint files: {e}"))?;
    if !checkout.status.success() {
        let stderr = String::from_utf8_lossy(&checkout.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            "git checkout checkpoint failed".to_string()
        } else {
            stderr
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Shared Subprocess Helper (Windows CREATE_NO_WINDOW + .cmd/.bat support)
// ---------------------------------------------------------------------------

/// Removes the server's own launcher environment (auth/shutdown tokens, desktop sidecar
/// switches, ports) from a child that runs agent or user code. Callers add back the
/// per-turn variables a provider needs (Fast Tools MCP, GitLab shim) explicitly.
pub fn strip_inherited_saint_env(cmd: &mut Command) {
    for (key, _) in std::env::vars_os() {
        if key
            .to_str()
            .is_some_and(saint_terminal::should_strip_env_key)
        {
            cmd.env_remove(&key);
        }
    }
}

pub fn build_spawn_command(bin_path: &Path) -> Command {
    // Rust quotes batch paths and arguments together for cmd.exe, including spaces and JSON.
    let mut cmd = Command::new(bin_path);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    strip_inherited_saint_env(&mut cmd);
    cmd
}

// ---------------------------------------------------------------------------
// Reasoning (thinking) rows
// ---------------------------------------------------------------------------

/// Thinking is published as one stable `task.progress` row per reasoning block, updated in
/// place while it streams. The web renders rows labeled "Reasoning trace" that carry a
/// `data.toolCallId` as a reasoning block; per-token rows with any other label are not.
pub const REASONING_ACTIVITY_TONE: &str = "tool";
pub const REASONING_ACTIVITY_KIND: &str = "task.progress";
pub const REASONING_ACTIVITY_SUMMARY: &str = "Reasoning trace";
const REASONING_PREVIEW_INTERVAL: Duration = Duration::from_millis(250);
const MAX_REASONING_DETAIL_CHARS: usize = 8_000;

#[derive(Debug, Clone, PartialEq)]
pub struct ReasoningActivity {
    pub id: String,
    pub created_at: String,
    pub payload: Value,
}

struct ActiveReasoningBlock {
    item_id: String,
    created_at: String,
    text: String,
    last_emit: Option<std::time::Instant>,
}

/// Coalesces streamed thinking chunks for one turn into stable reasoning rows.
pub struct ReasoningTracker {
    thread_id: String,
    turn_id: String,
    next_index: u32,
    active: Option<ActiveReasoningBlock>,
}

/// Returns the text when it has visible content once HTML comments are removed.
fn readable_reasoning_detail(text: &str) -> Option<&str> {
    let trimmed = text.trim();
    let mut rest = trimmed;
    let mut visible = false;
    while !rest.is_empty() {
        match rest.find("<!--") {
            Some(start) => {
                if !rest[..start].trim().is_empty() {
                    visible = true;
                    break;
                }
                match rest[start + 4..].find("-->") {
                    Some(end) => rest = &rest[start + 4 + end + 3..],
                    None => {
                        visible = true;
                        break;
                    }
                }
            }
            None => {
                visible = !rest.trim().is_empty();
                break;
            }
        }
    }
    visible.then_some(trimmed)
}

fn truncate_reasoning_detail(text: &str) -> String {
    if text.chars().count() <= MAX_REASONING_DETAIL_CHARS {
        return text.to_string();
    }
    let mut out: String = text.chars().take(MAX_REASONING_DETAIL_CHARS - 3).collect();
    out.push_str("...");
    out
}

impl ReasoningTracker {
    pub fn new(thread_id: &str, turn_id: &str) -> Self {
        Self {
            thread_id: thread_id.to_string(),
            turn_id: turn_id.to_string(),
            next_index: 0,
            active: None,
        }
    }

    fn row(&self, block: &ActiveReasoningBlock, status: &str) -> Option<ReasoningActivity> {
        let detail = readable_reasoning_detail(&block.text)?;
        Some(ReasoningActivity {
            id: format!("provider-reasoning:{}:{}", self.thread_id, block.item_id),
            created_at: block.created_at.clone(),
            payload: json!({
                "status": status,
                "detail": truncate_reasoning_detail(detail),
                "data": { "toolCallId": block.item_id },
            }),
        })
    }

    /// Appends a thinking chunk, opening a block when none is active. Returns an in-progress
    /// row at most every 250ms; the settled row always carries the full text.
    pub fn push(
        &mut self,
        chunk: &str,
        created_at: &str,
        now: std::time::Instant,
    ) -> Option<ReasoningActivity> {
        if chunk.is_empty() {
            return None;
        }
        if self.active.is_none() {
            self.next_index += 1;
            self.active = Some(ActiveReasoningBlock {
                item_id: format!("{}:reasoning-{}", self.turn_id, self.next_index),
                created_at: created_at.to_string(),
                text: String::new(),
                last_emit: None,
            });
        }
        let block = self.active.as_mut()?;
        block.text.push_str(chunk);
        let due = match block.last_emit {
            Some(last) => now.duration_since(last) >= REASONING_PREVIEW_INTERVAL,
            None => true,
        };
        if !due {
            return None;
        }
        let block = self.active.as_ref()?;
        let row = self.row(block, "inProgress")?;
        if let Some(block) = self.active.as_mut() {
            block.last_emit = Some(now);
        }
        Some(row)
    }

    /// Closes the active block with `status` (`completed` or `failed`).
    pub fn settle(&mut self, status: &str) -> Option<ReasoningActivity> {
        let block = self.active.take()?;
        self.row(&block, status)
    }
}

// ---------------------------------------------------------------------------
// Assistant text segments
// ---------------------------------------------------------------------------

/// A turn's assistant text is split into one message per segment: text that follows tool
/// calls or thinking starts a new message placed after those rows, instead of being glued
/// onto the previous text without a break.
pub struct AssistantSegment {
    pub msg_id: String,
    pub created_at: String,
    /// True once an earlier segment of this turn was finalized as its own message.
    pub sealed_any: bool,
    break_pending: bool,
}

/// A finished segment to persist as a complete (non-streaming) assistant message.
#[derive(Debug, PartialEq)]
pub struct SealedSegment {
    pub msg_id: String,
    pub created_at: String,
    pub text: String,
}

impl AssistantSegment {
    pub fn new(msg_id: &str, created_at: &str) -> Self {
        Self {
            msg_id: msg_id.to_string(),
            created_at: created_at.to_string(),
            sealed_any: false,
            break_pending: false,
        }
    }

    /// Non-text output (a tool call or thinking) happened; the next text starts a new message.
    pub fn mark_break(&mut self) {
        self.break_pending = true;
    }

    /// Call before appending a text chunk. Returns the previous segment when it must be
    /// finalized first, and stamps a new segment with `now` so it sorts after earlier rows.
    pub fn before_text(&mut self, accumulated: &mut String, now: &str) -> Option<SealedSegment> {
        let mut sealed = None;
        if self.break_pending && !accumulated.is_empty() {
            sealed = Some(SealedSegment {
                msg_id: std::mem::replace(&mut self.msg_id, format!("msg-{}", Uuid::new_v4())),
                created_at: self.created_at.clone(),
                text: std::mem::take(accumulated),
            });
            self.sealed_any = true;
        }
        if accumulated.is_empty() {
            self.created_at = now.to_string();
        }
        self.break_pending = false;
        sealed
    }
}

fn now_iso_millis() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

// ---------------------------------------------------------------------------
// Shared ACP Stdio Client (`antigravity`, `cursor`, `devin`, `droid`, `grok`, `omp`)
// ---------------------------------------------------------------------------

pub struct AcpTurnParams<'a> {
    pub state: &'a Arc<AppState>,
    pub provider: &'a str,
    pub bin_path: &'a Path,
    pub thread_id: &'a str,
    pub turn_id: &'a str,
    pub cwd: Option<&'a str>,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub runtime_mode: &'a str,
    pub resume_id: Option<&'a str>,
    pub prompt: &'a str,
    pub image_attachments: &'a [(PathBuf, String)],
    pub fast_tools_mcp_url: Option<&'a str>,
    pub fast_tools_mcp_token: Option<&'a str>,
}

pub enum AcpTurnOutcome {
    Completed,
    Interrupted,
    FallbackToCli(String),
    Failed(String),
}

pub fn provider_supports_acp(provider: &str) -> bool {
    matches!(
        provider,
        "antigravity" | "cursor" | "devin" | "droid" | "grok" | "omp"
    )
}

fn acp_subcommand_args(provider: &str) -> Vec<&'static str> {
    match provider {
        "antigravity" => vec!["acp"],
        "cursor" => vec!["acp"],
        "devin" => vec!["acp"],
        "droid" => vec!["exec", "--output-format", "acp"],
        "grok" => vec!["acp"],
        "omp" => vec!["acp"],
        _ => vec!["acp"],
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_acp_turn<FDelta, FAct, FReason, FSeal>(
    params: &AcpTurnParams<'_>,
    cancel_rx: &mut oneshot::Receiver<()>,
    accumulated_text: &mut String,
    observed_resume_id: &mut Option<String>,
    reasoning: &mut ReasoningTracker,
    segment: &mut AssistantSegment,
    emit_delta: &FDelta,
    emit_act: &FAct,
    emit_reasoning: &FReason,
    seal_message: &FSeal,
) -> AcpTurnOutcome
where
    FDelta: Fn(&AppState, &str, &str, &str, &str, &str, &str),
    FAct: Fn(&AppState, &str, &str, &str, &str, &str, Value),
    FReason: Fn(&AppState, &str, &str, &ReasoningActivity),
    FSeal: Fn(&AppState, &str, &str, &SealedSegment),
{
    let mut cmd = build_spawn_command(params.bin_path);
    for arg in acp_subcommand_args(params.provider) {
        cmd.arg(arg);
    }
    if params.provider == "antigravity" {
        cmd.env("NO_BROWSER", "true")
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let cwd_str = params.cwd.filter(|s| Path::new(s).is_dir()).unwrap_or(".");
    cmd.current_dir(cwd_str);
    for (k, v) in params.state.gitlab_auth.child_env_for_scope(None).await {
        cmd.env(k, v);
    }

    // Stop the whole tree (npm shim -> node) with the child, not just the shim.
    let (mut child, _tree) = match saint_providers::process_tree::spawn(&mut cmd) {
        Ok(spawned) => spawned,
        Err(e) => {
            return AcpTurnOutcome::FallbackToCli(format!(
                "Failed to spawn {} acp: {e}",
                params.provider
            ));
        }
    };
    let Some(mut stdin) = child.stdin.take() else {
        return AcpTurnOutcome::FallbackToCli("ACP stdin unavailable".to_string());
    };
    let Some(stdout) = child.stdout.take() else {
        return AcpTurnOutcome::FallbackToCli("ACP stdout unavailable".to_string());
    };
    let stderr = child.stderr.take();
    let stderr_task = tokio::spawn(async move {
        let mut buf = String::new();
        if let Some(mut s) = stderr {
            let _ = s.read_to_string(&mut buf).await;
        }
        buf
    });
    let mut lines = BufReader::new(stdout).lines();

    async fn send_rpc(
        stdin: &mut tokio::process::ChildStdin,
        payload: Value,
    ) -> Result<(), String> {
        let line = format!("{payload}\n");
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| format!("ACP write error: {e}"))?;
        let _ = stdin.flush().await;
        Ok(())
    }

    if let Err(e) = send_rpc(
        &mut stdin,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": { "name": "saint", "version": env!("CARGO_PKG_VERSION") }
            }
        }),
    )
    .await
    {
        let _ = child.kill().await;
        return AcpTurnOutcome::FallbackToCli(e);
    }

    let mcp_servers_val = match (params.fast_tools_mcp_url, params.fast_tools_mcp_token) {
        (Some(url), Some(token)) => json!([{
            "name": "saint-fast-tools",
            "type": "http",
            "url": url,
            "headers": [{ "name": "Authorization", "value": format!("Bearer {token}") }],
        }]),
        _ => json!([]),
    };

    let target_model_label = params
        .model
        .filter(|m| !m.is_empty() && *m != "default" && *m != "auto")
        .map(|m| {
            if params.provider == "antigravity" {
                saint_providers::generic_cli::resolve_antigravity_cli_model_label(m, params.effort)
            } else {
                m.to_string()
            }
        });

    let mut initialized = false;
    let mut session_id: Option<String> = None;
    let mut next_id: u64 = 2;
    let mut session_req_id: Option<u64> = None;
    let mut model_req_id: Option<u64> = None;
    let mut prompt_req_id: Option<u64> = None;
    let mut available_models: Vec<Value> = Vec::new();
    let mut suppress_load_replay = false;

    loop {
        tokio::select! {
            _ = &mut *cancel_rx => {
                if let Some(ref sid) = session_id {
                    let _ = send_rpc(&mut stdin, json!({
                        "jsonrpc": "2.0",
                        "method": "session/cancel",
                        "params": { "sessionId": sid }
                    })).await;
                }
                let _ = child.kill().await;
                return AcpTurnOutcome::Interrupted;
            }
            line_res = lines.next_line() => {
                match line_res {
                    Ok(Some(line)) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() { continue; }
                        let Ok(val) = serde_json::from_str::<Value>(trimmed) else { continue; };

                        if let Some(method) = val.get("method").and_then(Value::as_str) {
                            if method == "session/request_permission" {
                                if let Some(req_id) = val.get("id").cloned() {
                                    let options = val
                                        .pointer("/params/options")
                                        .and_then(Value::as_array)
                                        .cloned()
                                        .unwrap_or_default();
                                    let pick_option = |prefer_allow: bool| -> String {
                                        if prefer_allow {
                                            options.iter()
                                                .find(|o| matches!(o.get("kind").and_then(Value::as_str), Some("allow_always" | "allow_once")))
                                                .or_else(|| options.first())
                                                .and_then(|o| o.get("optionId"))
                                                .and_then(Value::as_str)
                                                .unwrap_or("allow_once")
                                                .to_string()
                                        } else {
                                            options.iter()
                                                .find(|o| matches!(o.get("kind").and_then(Value::as_str), Some("reject_once" | "reject_always")))
                                                .and_then(|o| o.get("optionId"))
                                                .and_then(Value::as_str)
                                                .unwrap_or("reject_once")
                                                .to_string()
                                        }
                                    };

                                    let chosen_opt = if params.runtime_mode == "approval-required" {
                                        let approval_req_id = format!("apr-{}", Uuid::new_v4());
                                        let title = val
                                            .pointer("/params/toolCall/title")
                                            .and_then(Value::as_str)
                                            .unwrap_or("Tool approval requested");
                                        let rx = params
                                            .state
                                            .turn_runtime
                                            .register_pending_approval(
                                                params.state,
                                                params.thread_id,
                                                &approval_req_id,
                                            )
                                            .await;
                                        emit_act(
                                            params.state,
                                            params.thread_id,
                                            params.turn_id,
                                            "approval",
                                            "approval.requested",
                                            title,
                                            json!({
                                                "requestId": approval_req_id,
                                                "requestKind": "tool",
                                                "detail": val.get("params").cloned().unwrap_or(Value::Null),
                                            }),
                                        );
                                        let decision = tokio::select! {
                                            _ = &mut *cancel_rx => {
                                                let _ = child.kill().await;
                                                return AcpTurnOutcome::Interrupted;
                                            }
                                            res = rx => res.unwrap_or_else(|_| "decline".to_string()),
                                        };
                                        pick_option(matches!(decision.as_str(), "accept" | "acceptForSession"))
                                    } else {
                                        pick_option(true)
                                    };

                                    let _ = send_rpc(&mut stdin, json!({
                                        "jsonrpc": "2.0",
                                        "id": req_id,
                                        "result": {
                                            "outcome": { "outcome": "selected", "optionId": chosen_opt }
                                        }
                                    })).await;
                                }
                                continue;
                            }

                            if method == "session/update" {
                                let update = val.pointer("/params/update").unwrap_or(&Value::Null);
                                let utype = update.get("sessionUpdate").and_then(Value::as_str).unwrap_or("");
                                if suppress_load_replay && utype != "usage_update" {
                                    continue;
                                }
                                // Any other visible update ends the current thinking block.
                                if !matches!(utype, "agent_thought_chunk" | "usage_update") {
                                    if let Some(row) = reasoning.settle("completed") {
                                        emit_reasoning(params.state, params.thread_id, params.turn_id, &row);
                                    }
                                }
                                match utype {
                                    "agent_message_chunk" => {
                                        if let Some(txt) = update.pointer("/content/text").and_then(Value::as_str) {
                                            if !txt.is_empty() {
                                                if let Some(sealed) = segment.before_text(accumulated_text, &now_iso_millis()) {
                                                    seal_message(params.state, params.thread_id, params.turn_id, &sealed);
                                                }
                                                accumulated_text.push_str(txt);
                                                emit_delta(
                                                    params.state,
                                                    params.thread_id,
                                                    params.turn_id,
                                                    &segment.msg_id,
                                                    &segment.created_at,
                                                    txt,
                                                    accumulated_text,
                                                );
                                            }
                                        }
                                    }
                                    "agent_thought_chunk" => {
                                        segment.mark_break();
                                        if let Some(txt) = update.pointer("/content/text").and_then(Value::as_str) {
                                            let created_at = chrono::Utc::now()
                                                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                                            if let Some(row) =
                                                reasoning.push(txt, &created_at, std::time::Instant::now())
                                            {
                                                emit_reasoning(params.state, params.thread_id, params.turn_id, &row);
                                            }
                                        }
                                    }
                                    "tool_call" | "tool_call_update" => {
                                        segment.mark_break();
                                        let title = update
                                            .get("title")
                                            .and_then(Value::as_str)
                                            .unwrap_or("Tool call");
                                        let status = update.get("status").and_then(Value::as_str).unwrap_or("");
                                        let kind = if matches!(status, "completed" | "failed") {
                                            "tool.completed"
                                        } else {
                                            "tool.started"
                                        };
                                        emit_act(
                                            params.state,
                                            params.thread_id,
                                            params.turn_id,
                                            if status == "failed" { "error" } else { "tool" },
                                            kind,
                                            title,
                                            update.clone(),
                                        );
                                    }
                                    "usage_update" => {
                                        emit_act(
                                            params.state,
                                            params.thread_id,
                                            params.turn_id,
                                            "info",
                                            "context-window.updated",
                                            "Context usage updated",
                                            update.clone(),
                                        );
                                    }
                                    _ => {}
                                }
                                continue;
                            }
                        }

                        let resp_id = val.get("id").and_then(Value::as_u64);
                        if let Some(err) = val.get("error") {
                            let msg = err
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("ACP error")
                                .to_string();
                            if !initialized {
                                let _ = child.kill().await;
                                return AcpTurnOutcome::FallbackToCli(msg);
                            }
                            if resp_id == session_req_id && params.resume_id.is_some() && session_id.is_none() {
                                suppress_load_replay = false;
                                let new_id = next_id;
                                next_id += 1;
                                session_req_id = Some(new_id);
                                if let Err(e) = send_rpc(&mut stdin, json!({
                                    "jsonrpc": "2.0",
                                    "id": new_id,
                                    "method": "session/new",
                                    "params": { "cwd": cwd_str, "mcpServers": mcp_servers_val }
                                })).await {
                                    let _ = child.kill().await;
                                    return AcpTurnOutcome::Failed(e);
                                }
                                continue;
                            }
                            if resp_id == model_req_id {
                                // Ignore model-selection errors and still issue prompt.
                            } else {
                                let _ = child.kill().await;
                                return AcpTurnOutcome::Failed(msg);
                            }
                        }

                        if resp_id == Some(1) {
                            initialized = true;
                            let supports_resume = val
                                .pointer("/result/agentCapabilities/sessionCapabilities/resume")
                                .is_some_and(|v| !v.is_null());
                            let sid_req = next_id;
                            next_id += 1;
                            session_req_id = Some(sid_req);
                            let send_res = if let Some(rid) = params.resume_id {
                                if supports_resume {
                                    send_rpc(&mut stdin, json!({
                                        "jsonrpc": "2.0",
                                        "id": sid_req,
                                        "method": "session/resume",
                                        "params": { "sessionId": rid, "cwd": cwd_str, "mcpServers": mcp_servers_val }
                                    })).await
                                } else {
                                    suppress_load_replay = true;
                                    send_rpc(&mut stdin, json!({
                                        "jsonrpc": "2.0",
                                        "id": sid_req,
                                        "method": "session/load",
                                        "params": { "sessionId": rid, "cwd": cwd_str, "mcpServers": mcp_servers_val }
                                    })).await
                                }
                            } else {
                                send_rpc(&mut stdin, json!({
                                    "jsonrpc": "2.0",
                                    "id": sid_req,
                                    "method": "session/new",
                                    "params": { "cwd": cwd_str, "mcpServers": mcp_servers_val }
                                })).await
                            };
                            if let Err(e) = send_res {
                                let _ = child.kill().await;
                                return AcpTurnOutcome::Failed(e);
                            }
                            continue;
                        }

                        if resp_id.is_some() && resp_id == session_req_id && session_id.is_none() {
                            suppress_load_replay = false;
                            let sid = val
                                .pointer("/result/sessionId")
                                .and_then(Value::as_str)
                                .map(ToString::to_string)
                                .or_else(|| params.resume_id.map(ToString::to_string))
                                .unwrap_or_default();
                            if sid.is_empty() {
                                let _ = child.kill().await;
                                return AcpTurnOutcome::Failed("ACP session returned empty sessionId".to_string());
                            }
                            *observed_resume_id = Some(sid.clone());
                            session_id = Some(sid.clone());
                            if let Some(arr) = val.pointer("/result/models/availableModels").and_then(Value::as_array) {
                                available_models = arr.clone();
                            }

                            if let Some(ref wanted) = target_model_label {
                                let wanted_lc = wanted.to_ascii_lowercase();
                                let matched_id = available_models.iter().find_map(|m| {
                                    let mid = m.get("modelId").and_then(Value::as_str)?;
                                    let name = m.get("name").and_then(Value::as_str).unwrap_or("");
                                    if mid.eq_ignore_ascii_case(wanted)
                                        || name.eq_ignore_ascii_case(wanted)
                                        || name.to_ascii_lowercase().contains(&wanted_lc)
                                    {
                                        Some(mid.to_string())
                                    } else {
                                        None
                                    }
                                });
                                if let Some(mid) = matched_id {
                                    let mreq = next_id;
                                    next_id += 1;
                                    model_req_id = Some(mreq);
                                    let _ = send_rpc(&mut stdin, json!({
                                        "jsonrpc": "2.0",
                                        "id": mreq,
                                        "method": "session/set_model",
                                        "params": { "sessionId": sid, "modelId": mid }
                                    })).await;
                                    continue;
                                }
                            }
                        }

                        // Issue `session/prompt` once session (and optional model switch) is ready.
                        if session_id.is_some()
                            && prompt_req_id.is_none()
                            && (resp_id == session_req_id || resp_id == model_req_id)
                        {
                            let sid = session_id.clone().unwrap_or_default();
                            let mut blocks: Vec<Value> = Vec::new();
                            for (img_path, mime) in params.image_attachments {
                                if let Ok(bytes) = std::fs::read(img_path) {
                                    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                                    blocks.push(json!({
                                        "type": "image",
                                        "mimeType": mime,
                                        "data": b64,
                                    }));
                                }
                            }
                            let text_body = if params.prompt.trim().is_empty() && !params.image_attachments.is_empty() {
                                "Please inspect the attached image(s)."
                            } else {
                                params.prompt
                            };
                            if !text_body.is_empty() {
                                blocks.push(json!({ "type": "text", "text": text_body }));
                            }
                            let preq = next_id;
                            next_id += 1;
                            prompt_req_id = Some(preq);
                            if let Err(e) = send_rpc(&mut stdin, json!({
                                "jsonrpc": "2.0",
                                "id": preq,
                                "method": "session/prompt",
                                "params": { "sessionId": sid, "prompt": blocks }
                            })).await {
                                let _ = child.kill().await;
                                return AcpTurnOutcome::Failed(e);
                            }
                            continue;
                        }

                        if resp_id.is_some() && resp_id == prompt_req_id {
                            let _ = child.kill().await;
                            return AcpTurnOutcome::Completed;
                        }
                    }
                    Ok(None) | Err(_) => break,
                }
            }
        }
    }

    let stderr_out = stderr_task.await.unwrap_or_default();
    let _ = child.kill().await;
    if !initialized {
        return AcpTurnOutcome::FallbackToCli(stderr_out.trim().to_string());
    }
    if !accumulated_text.is_empty() || segment.sealed_any {
        return AcpTurnOutcome::Completed;
    }
    let msg = if stderr_out.trim().is_empty() {
        format!("{} ACP closed before completing the turn.", params.provider)
    } else {
        stderr_out.trim().to_string()
    };
    AcpTurnOutcome::Failed(msg)
}

// ---------------------------------------------------------------------------
// Codex `app-server` JSON-RPC Client (Streaming + Steer + Approvals + RateLimits)
// ---------------------------------------------------------------------------

pub struct CodexAppServerTurnParams<'a> {
    pub state: &'a Arc<AppState>,
    pub bin_path: &'a Path,
    pub thread_id: &'a str,
    pub turn_id: &'a str,
    pub cwd: Option<&'a str>,
    pub codex_home: Option<PathBuf>,
    pub fast_mode: Option<bool>,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub runtime_mode: &'a str,
    pub resume_id: Option<&'a str>,
    pub prompt: &'a str,
    pub image_attachments: &'a [(PathBuf, String)],
    pub fast_tools_mcp_url: Option<&'a str>,
    pub fast_tools_mcp_token: Option<&'a str>,
}

pub enum CodexTurnOutcome {
    Completed,
    Interrupted,
    FallbackToExec(String),
    Failed(String),
}

fn map_codex_runtime_mode(runtime_mode: &str) -> (&'static str, &'static str, &'static str) {
    match runtime_mode {
        "approval-required" => ("untrusted", "user", "read-only"),
        "auto" => ("on-request", "auto_review", "workspace-write"),
        _ => ("never", "user", "danger-full-access"),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_codex_app_server_turn<FDelta, FAct, FReason, FSeal>(
    params: &CodexAppServerTurnParams<'_>,
    cancel_rx: &mut oneshot::Receiver<()>,
    steer_rx: &mut mpsc::UnboundedReceiver<String>,
    accumulated_text: &mut String,
    observed_resume_id: &mut Option<String>,
    reasoning: &mut ReasoningTracker,
    segment: &mut AssistantSegment,
    emit_delta: &FDelta,
    emit_act: &FAct,
    emit_reasoning: &FReason,
    seal_message: &FSeal,
) -> CodexTurnOutcome
where
    FDelta: Fn(&AppState, &str, &str, &str, &str, &str, &str),
    FAct: Fn(&AppState, &str, &str, &str, &str, &str, Value),
    FReason: Fn(&AppState, &str, &str, &ReasoningActivity),
    FSeal: Fn(&AppState, &str, &str, &SealedSegment),
{
    // Reasoning item and summary part currently streaming; a new part is a new paragraph.
    let mut current_reasoning: Option<(String, i64)> = None;
    // Each Codex `agentMessage` item is its own message.
    let mut current_text_item: Option<String> = None;
    let mut cmd = build_spawn_command(params.bin_path);
    if let Some(ref home) = params.codex_home {
        cmd.env("CODEX_HOME", home);
    }
    if let (Some(url), Some(token)) = (params.fast_tools_mcp_url, params.fast_tools_mcp_token) {
        cmd.args([
            "-c",
            &format!(
                "mcp_servers.saint_fast_tools.url={}",
                serde_json::to_string(url).unwrap_or_default()
            ),
            "-c",
            "mcp_servers.saint_fast_tools.bearer_token_env_var=\"SAINT_FAST_TOOLS_MCP_TOKEN\"",
        ]);
        cmd.env("SAINT_FAST_TOOLS_MCP_TOKEN", token);
    }
    cmd.arg("app-server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let cwd_str = params.cwd.filter(|s| Path::new(s).is_dir()).unwrap_or(".");
    cmd.current_dir(cwd_str);
    for (k, v) in params.state.gitlab_auth.child_env_for_scope(None).await {
        cmd.env(k, v);
    }

    // Stop the whole tree (npm shim -> node) with the child, not just the shim.
    let (mut child, _tree) = match saint_providers::process_tree::spawn(&mut cmd) {
        Ok(spawned) => spawned,
        Err(e) => {
            return CodexTurnOutcome::FallbackToExec(format!(
                "Failed to start codex app-server: {e}"
            ));
        }
    };
    let Some(mut stdin) = child.stdin.take() else {
        return CodexTurnOutcome::FallbackToExec("codex app-server stdin unavailable".to_string());
    };
    let Some(stdout) = child.stdout.take() else {
        return CodexTurnOutcome::FallbackToExec("codex app-server stdout unavailable".to_string());
    };
    let stderr = child.stderr.take();
    let stderr_task = tokio::spawn(async move {
        let mut buf = String::new();
        if let Some(mut s) = stderr {
            let _ = s.read_to_string(&mut buf).await;
        }
        buf
    });
    let mut lines = BufReader::new(stdout).lines();

    async fn send_rpc(
        stdin: &mut tokio::process::ChildStdin,
        payload: Value,
    ) -> Result<(), String> {
        let line = format!("{payload}\n");
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| format!("codex app-server write error: {e}"))?;
        let _ = stdin.flush().await;
        Ok(())
    }

    if let Err(e) = send_rpc(
        &mut stdin,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "clientInfo": { "name": "saint", "version": env!("CARGO_PKG_VERSION") },
                "capabilities": { "experimentalApi": true }
            }
        }),
    )
    .await
    {
        let _ = child.kill().await;
        return CodexTurnOutcome::FallbackToExec(e);
    }

    let (approval_policy, approvals_reviewer, sandbox) =
        map_codex_runtime_mode(params.runtime_mode);
    let mut initialized = false;
    let mut provider_thread_id: Option<String> = None;
    let mut provider_turn_id: Option<String> = None;
    let mut next_id: u64 = 2;
    let mut thread_open_req_id: Option<u64> = None;
    let mut turn_start_req_id: Option<u64> = None;

    loop {
        tokio::select! {
            _ = &mut *cancel_rx => {
                if let (Some(ref ptid), Some(ref pturn)) = (&provider_thread_id, &provider_turn_id) {
                    let int_id = next_id;
                    let _ = send_rpc(&mut stdin, json!({
                        "jsonrpc": "2.0",
                        "id": int_id,
                        "method": "turn/interrupt",
                        "params": { "threadId": ptid, "turnId": pturn }
                    })).await;
                    tokio::time::sleep(Duration::from_millis(120)).await;
                }
                let _ = child.kill().await;
                return CodexTurnOutcome::Interrupted;
            }
            steer_msg = steer_rx.recv() => {
                if let Some(text) = steer_msg {
                    if let (Some(ref ptid), Some(ref pturn)) = (&provider_thread_id, &provider_turn_id) {
                        let s_id = next_id;
                        next_id += 1;
                        let _ = send_rpc(&mut stdin, json!({
                            "jsonrpc": "2.0",
                            "id": s_id,
                            "method": "turn/steer",
                            "params": {
                                "threadId": ptid,
                                "expectedTurnId": pturn,
                                "input": [{ "type": "text", "text": text }]
                            }
                        })).await;
                    }
                }
            }
            line_res = lines.next_line() => {
                match line_res {
                    Ok(Some(line)) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() { continue; }
                        let Ok(val) = serde_json::from_str::<Value>(trimmed) else { continue; };

                        // Handle server -> client JSON-RPC requests & notifications
                        if let Some(method) = val.get("method").and_then(Value::as_str) {
                            let rpc_id = val.get("id").cloned();
                            match method {
                                "item/commandExecution/requestApproval"
                                | "item/fileChange/requestApproval"
                                | "item/fileRead/requestApproval"
                                | "item/permissions/requestApproval"
                                | "mcpServer/elicitation/request" => {
                                    if let Some(id_val) = rpc_id {
                                        let decision = if params.runtime_mode == "full-access" {
                                            "accept".to_string()
                                        } else {
                                            let req_id = format!("apr-{}", Uuid::new_v4());
                                            let rx = params
                                                .state
                                                .turn_runtime
                                                .register_pending_approval(params.state, params.thread_id, &req_id)
                                                .await;
                                            let summary = val
                                                .pointer("/params/command")
                                                .or_else(|| val.pointer("/params/reason"))
                                                .and_then(Value::as_str)
                                                .unwrap_or("Codex approval requested");
                                            emit_act(
                                                params.state,
                                                params.thread_id,
                                                params.turn_id,
                                                "approval",
                                                "approval.requested",
                                                summary,
                                                json!({
                                                    "requestId": req_id,
                                                    "method": method,
                                                    "detail": val.get("params").cloned().unwrap_or(Value::Null),
                                                }),
                                            );
                                            tokio::select! {
                                                _ = &mut *cancel_rx => {
                                                    let _ = child.kill().await;
                                                    return CodexTurnOutcome::Interrupted;
                                                }
                                                res = rx => res.unwrap_or_else(|_| "decline".to_string()),
                                            }
                                        };
                                        let result_body = if method == "item/permissions/requestApproval" {
                                            let perms = if matches!(decision.as_str(), "accept" | "acceptForSession") {
                                                val.pointer("/params/permissions").cloned().unwrap_or_else(|| json!({}))
                                            } else {
                                                json!({})
                                            };
                                            json!({
                                                "permissions": perms,
                                                "scope": if decision == "acceptForSession" { "session" } else { "turn" },
                                            })
                                        } else if method == "mcpServer/elicitation/request" {
                                            json!({ "action": if matches!(decision.as_str(), "accept" | "acceptForSession") { "accept" } else { "decline" } })
                                        } else {
                                            json!({ "decision": decision })
                                        };
                                        let _ = send_rpc(&mut stdin, json!({
                                            "jsonrpc": "2.0",
                                            "id": id_val,
                                            "result": result_body,
                                        })).await;
                                    }
                                }
                                "item/tool/requestUserInput" => {
                                    if let Some(id_val) = rpc_id {
                                        let req_id = format!("uin-{}", Uuid::new_v4());
                                        let rx = params
                                            .state
                                            .turn_runtime
                                            .register_pending_user_input(params.state, params.thread_id, &req_id)
                                            .await;
                                        emit_act(
                                            params.state,
                                            params.thread_id,
                                            params.turn_id,
                                            "approval",
                                            "user-input.requested",
                                            "Codex requested user input",
                                            json!({
                                                "requestId": req_id,
                                                "questions": val.pointer("/params/questions").cloned().unwrap_or_else(|| json!([])),
                                            }),
                                        );
                                        let answers = tokio::select! {
                                            _ = &mut *cancel_rx => {
                                                let _ = child.kill().await;
                                                return CodexTurnOutcome::Interrupted;
                                            }
                                            res = rx => res.unwrap_or_else(|_| json!({})),
                                        };
                                        let _ = send_rpc(&mut stdin, json!({
                                            "jsonrpc": "2.0",
                                            "id": id_val,
                                            "result": { "answers": answers },
                                        })).await;
                                    }
                                }
                                "item/agentMessage/delta" => {
                                    if let Some(delta) = val.pointer("/params/delta").and_then(Value::as_str) {
                                        if !delta.is_empty() {
                                            let item_id = val.pointer("/params/itemId").and_then(Value::as_str);
                                            if let Some(item_id) = item_id {
                                                if current_text_item.as_deref().is_some_and(|cur| cur != item_id) {
                                                    segment.mark_break();
                                                }
                                                current_text_item = Some(item_id.to_string());
                                            }
                                            if let Some(sealed) = segment.before_text(accumulated_text, &now_iso_millis()) {
                                                seal_message(params.state, params.thread_id, params.turn_id, &sealed);
                                            }
                                            accumulated_text.push_str(delta);
                                            emit_delta(
                                                params.state,
                                                params.thread_id,
                                                params.turn_id,
                                                &segment.msg_id,
                                                &segment.created_at,
                                                delta,
                                                accumulated_text,
                                            );
                                        }
                                    }
                                }
                                "item/reasoning/summaryTextDelta" => {
                                    if let Some(delta) = val.pointer("/params/delta").and_then(Value::as_str) {
                                        let item_id = val.pointer("/params/itemId").and_then(Value::as_str).unwrap_or("");
                                        let part = val.pointer("/params/summaryIndex").and_then(Value::as_i64).unwrap_or(0);
                                        let mut chunk = String::new();
                                        match &current_reasoning {
                                            Some((cur, _)) if cur != item_id => {
                                                if let Some(row) = reasoning.settle("completed") {
                                                    emit_reasoning(params.state, params.thread_id, params.turn_id, &row);
                                                }
                                            }
                                            Some((_, cur_part)) if *cur_part != part => chunk.push_str("\n\n"),
                                            _ => {}
                                        }
                                        current_reasoning = Some((item_id.to_string(), part));
                                        chunk.push_str(delta);
                                        segment.mark_break();
                                        if let Some(row) = reasoning.push(&chunk, &now_iso_millis(), std::time::Instant::now()) {
                                            emit_reasoning(params.state, params.thread_id, params.turn_id, &row);
                                        }
                                    }
                                }
                                "item/started" | "item/completed" => {
                                    if let Some(item) = val.pointer("/params/item") {
                                        let itype = item.get("type").and_then(Value::as_str).unwrap_or("");
                                        if itype == "reasoning" && method == "item/completed" {
                                            // Without streamed summary deltas the completed item is the only copy.
                                            if current_reasoning.is_none() {
                                                let summary = item
                                                    .get("summary")
                                                    .and_then(Value::as_array)
                                                    .map(|parts| {
                                                        parts
                                                            .iter()
                                                            .filter_map(|p| p.as_str().or_else(|| p.get("text").and_then(Value::as_str)))
                                                            .map(str::trim)
                                                            .filter(|p| !p.is_empty())
                                                            .collect::<Vec<_>>()
                                                            .join("\n\n")
                                                    })
                                                    .unwrap_or_default();
                                                let _ = reasoning.push(&summary, &now_iso_millis(), std::time::Instant::now());
                                            }
                                            if let Some(row) = reasoning.settle("completed") {
                                                emit_reasoning(params.state, params.thread_id, params.turn_id, &row);
                                            }
                                            current_reasoning = None;
                                            segment.mark_break();
                                        } else if method == "item/started" && itype != "reasoning" {
                                            if let Some(row) = reasoning.settle("completed") {
                                                emit_reasoning(params.state, params.thread_id, params.turn_id, &row);
                                            }
                                            current_reasoning = None;
                                        }
                                        if matches!(
                                            itype,
                                            "commandExecution" | "command_execution" | "fileChange" | "file_change" | "mcpToolCall" | "mcp_tool_call" | "webSearch" | "web_search"
                                        ) {
                                            let summary = match itype {
                                                "commandExecution" | "command_execution" => format!(
                                                    "Ran {}",
                                                    item.get("command").and_then(Value::as_str).unwrap_or("command")
                                                ),
                                                "fileChange" | "file_change" => "Edited files".to_string(),
                                                "mcpToolCall" | "mcp_tool_call" => format!(
                                                    "Called {}",
                                                    item.get("tool").and_then(Value::as_str).unwrap_or("MCP tool")
                                                ),
                                                _ => "Searched web".to_string(),
                                            };
                                            emit_act(
                                                params.state,
                                                params.thread_id,
                                                params.turn_id,
                                                "tool",
                                                if method == "item/completed" { "tool.completed" } else { "tool.started" },
                                                &summary,
                                                item.clone(),
                                            );
                                        }
                                    }
                                }
                                "thread/tokenUsage/updated" => {
                                    emit_act(
                                        params.state,
                                        params.thread_id,
                                        params.turn_id,
                                        "info",
                                        "context-window.updated",
                                        "Context usage updated",
                                        val.get("params").cloned().unwrap_or(Value::Null),
                                    );
                                }
                                "turn/completed" => {
                                    let status = val
                                        .pointer("/params/turn/status")
                                        .or_else(|| val.pointer("/params/status"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("completed");
                                    let _ = child.kill().await;
                                    if status == "interrupted" {
                                        return CodexTurnOutcome::Interrupted;
                                    }
                                    if status == "failed" {
                                        let err_msg = val
                                            .pointer("/params/turn/error/message")
                                            .or_else(|| val.pointer("/params/error/message"))
                                            .and_then(Value::as_str)
                                            .unwrap_or("Codex turn failed.")
                                            .to_string();
                                        return CodexTurnOutcome::Failed(err_msg);
                                    }
                                    return CodexTurnOutcome::Completed;
                                }
                                _ => {}
                            }
                            continue;
                        }

                        let resp_id = val.get("id").and_then(Value::as_u64);
                        if let Some(err) = val.get("error") {
                            let msg = err
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("Codex app-server error")
                                .to_string();
                            if !initialized {
                                let _ = child.kill().await;
                                return CodexTurnOutcome::FallbackToExec(msg);
                            }
                            if resp_id == thread_open_req_id && params.resume_id.is_some() && provider_thread_id.is_none() {
                                let req_id = next_id;
                                next_id += 1;
                                thread_open_req_id = Some(req_id);
                                if let Err(e) = send_rpc(&mut stdin, json!({
                                    "jsonrpc": "2.0",
                                    "id": req_id,
                                    "method": "thread/start",
                                    "params": {
                                        "cwd": cwd_str,
                                        "approvalPolicy": approval_policy,
                                        "approvalsReviewer": approvals_reviewer,
                                        "sandbox": sandbox,
                                    }
                                })).await {
                                    let _ = child.kill().await;
                                    return CodexTurnOutcome::Failed(e);
                                }
                                continue;
                            }
                            let _ = child.kill().await;
                            return CodexTurnOutcome::Failed(msg);
                        }

                        if resp_id == Some(1) {
                            initialized = true;
                            let _ = send_rpc(&mut stdin, json!({
                                "jsonrpc": "2.0",
                                "method": "initialized",
                                "params": {}
                            })).await;
                            let req_id = next_id;
                            next_id += 1;
                            thread_open_req_id = Some(req_id);
                            let open_res = if let Some(rid) = params.resume_id {
                                send_rpc(&mut stdin, json!({
                                    "jsonrpc": "2.0",
                                    "id": req_id,
                                    "method": "thread/resume",
                                    "params": {
                                        "threadId": rid,
                                        "cwd": cwd_str,
                                        "approvalPolicy": approval_policy,
                                        "approvalsReviewer": approvals_reviewer,
                                        "sandbox": sandbox,
                                    }
                                })).await
                            } else {
                                send_rpc(&mut stdin, json!({
                                    "jsonrpc": "2.0",
                                    "id": req_id,
                                    "method": "thread/start",
                                    "params": {
                                        "cwd": cwd_str,
                                        "approvalPolicy": approval_policy,
                                        "approvalsReviewer": approvals_reviewer,
                                        "sandbox": sandbox,
                                    }
                                })).await
                            };
                            if let Err(e) = open_res {
                                let _ = child.kill().await;
                                return CodexTurnOutcome::Failed(e);
                            }
                            continue;
                        }

                        if resp_id.is_some() && resp_id == thread_open_req_id && provider_thread_id.is_none() {
                            let ptid = val
                                .pointer("/result/thread/id")
                                .or_else(|| val.pointer("/result/threadId"))
                                .and_then(Value::as_str)
                                .map(ToString::to_string)
                                .or_else(|| params.resume_id.map(ToString::to_string))
                                .unwrap_or_default();
                            if ptid.is_empty() {
                                let _ = child.kill().await;
                                return CodexTurnOutcome::FallbackToExec("codex app-server returned empty threadId".to_string());
                            }
                            *observed_resume_id = Some(ptid.clone());
                            provider_thread_id = Some(ptid.clone());

                            let mut input_items: Vec<Value> = Vec::new();
                            let prompt_text = if params.prompt.trim().is_empty() && !params.image_attachments.is_empty() {
                                "Please inspect the attached image(s)."
                            } else {
                                params.prompt
                            };
                            if !prompt_text.is_empty() {
                                input_items.push(json!({ "type": "text", "text": prompt_text }));
                            }
                            for (img_path, _) in params.image_attachments {
                                input_items.push(json!({
                                    "type": "localImage",
                                    "path": img_path.to_string_lossy(),
                                }));
                            }
                            let mut turn_params = json!({
                                "threadId": ptid,
                                "input": input_items,
                                // Ask for readable reasoning summaries; Codex omits them otherwise.
                                "summary": "auto",
                            });
                            if let Some(m) = params.model.filter(|m| !m.is_empty() && *m != "default" && *m != "auto") {
                                turn_params["model"] = json!(m);
                            }
                            if let Some(eff) = params.effort.filter(|e| !e.is_empty() && *e != "auto") {
                                turn_params["effort"] = json!(eff);
                            }
                            if let Some(fast) = params.fast_mode {
                                turn_params["serviceTier"] = json!(if fast { "fast" } else { "default" });
                            }
                            let treq = next_id;
                            next_id += 1;
                            turn_start_req_id = Some(treq);
                            if let Err(e) = send_rpc(&mut stdin, json!({
                                "jsonrpc": "2.0",
                                "id": treq,
                                "method": "turn/start",
                                "params": turn_params,
                            })).await {
                                let _ = child.kill().await;
                                return CodexTurnOutcome::Failed(e);
                            }
                            continue;
                        }

                        if resp_id.is_some() && resp_id == turn_start_req_id {
                            provider_turn_id = val
                                .pointer("/result/turn/id")
                                .or_else(|| val.pointer("/result/turnId"))
                                .and_then(Value::as_str)
                                .map(ToString::to_string);
                        }
                    }
                    Ok(None) | Err(_) => break,
                }
            }
        }
    }

    let stderr_out = stderr_task.await.unwrap_or_default();
    let _ = child.kill().await;
    if !initialized {
        return CodexTurnOutcome::FallbackToExec(stderr_out.trim().to_string());
    }
    if !accumulated_text.is_empty() || segment.sealed_any {
        return CodexTurnOutcome::Completed;
    }
    CodexTurnOutcome::Failed(if stderr_out.trim().is_empty() {
        "Codex app-server closed before completing the turn.".to_string()
    } else {
        stderr_out.trim().to_string()
    })
}

/// Queries `account/rateLimits/read` via a short-lived `codex app-server` subprocess
/// (used by Phase B Codex `resetCredits` usage parity).
pub async fn query_codex_rate_limits(bin_path: &Path, codex_home: Option<&Path>) -> Option<Value> {
    query_codex_catalog_or_limits(bin_path, codex_home, "account/rateLimits/read").await
}

pub async fn query_codex_catalog_or_limits(
    bin_path: &Path,
    codex_home: Option<&Path>,
    method: &str,
) -> Option<Value> {
    let mut cmd = build_spawn_command(bin_path);
    if let Some(home) = codex_home {
        cmd.env("CODEX_HOME", home);
    }
    cmd.arg("app-server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let (mut child, _tree) = saint_providers::process_tree::spawn(&mut cmd).ok()?;
    let mut stdin = child.stdin.take()?;
    let stdout = child.stdout.take()?;
    let mut lines = BufReader::new(stdout).lines();

    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "clientInfo": { "name": "saint", "version": env!("CARGO_PKG_VERSION") },
            "capabilities": { "experimentalApi": true }
        }
    });
    let _ = stdin.write_all(format!("{init}\n").as_bytes()).await;
    let _ = stdin.flush().await;

    let res = tokio::time::timeout(Duration::from_secs(6), async {
        let mut models = Vec::new();
        let mut cursor = Value::Null;
        let mut request_id = 1;
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(val) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            if val["id"].as_u64() != Some(request_id) {
                continue;
            }
            let result = val.get("result")?;
            if request_id == 1 {
                let initialized =
                    json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} });
                stdin
                    .write_all(format!("{initialized}\n").as_bytes())
                    .await
                    .ok()?;
            } else if method == "model/list" {
                let page = result
                    .get("data")
                    .or_else(|| result.get("items"))
                    .or_else(|| result.get("models"))?;
                models.extend(page.as_array()?.iter().cloned());
                let Some(next) = result["nextCursor"].as_str().filter(|s| !s.is_empty()) else {
                    return Some(Value::Array(models));
                };
                if cursor == next || request_id >= 101 {
                    return None;
                }
                cursor = json!(next);
            } else {
                return Some(result.clone());
            }
            request_id += 1;
            let params = if method == "model/list" {
                json!({ "cursor": cursor, "limit": 50, "includeHidden": false })
            } else {
                json!({})
            };
            let req =
                json!({ "jsonrpc": "2.0", "id": request_id, "method": method, "params": params });
            stdin.write_all(format!("{req}\n").as_bytes()).await.ok()?;
            stdin.flush().await.ok()?;
        }
        None
    })
    .await
    .ok()
    .flatten();

    let _ = child.kill().await;
    res
}

// ---------------------------------------------------------------------------
// Local CLI Project Import Discovery (`orchestration.listProjectImports`)
// ---------------------------------------------------------------------------

fn normalize_import_workspace_key(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches(['/', '\\']);
    let unified = trimmed.replace('\\', "/");
    if cfg!(windows) {
        unified.to_lowercase()
    } else {
        unified
    }
}

fn system_time_iso(time: Option<std::time::SystemTime>) -> String {
    match time {
        Some(t) => chrono::DateTime::<chrono::Utc>::from(t)
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        None => chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    }
}

pub fn discover_local_project_imports(
    home_dir: &Path,
    providers: &[String],
    existing_projects: &HashMap<String, String>,
) -> (Vec<Value>, Vec<Value>) {
    let wanted: HashSet<&str> = if providers.is_empty() {
        ["claudeAgent", "codex"].into_iter().collect()
    } else {
        providers
            .iter()
            .map(String::as_str)
            .filter(|p| matches!(*p, "claudeAgent" | "codex"))
            .collect()
    };

    struct ProjectAcc {
        workspace_root: String,
        providers: std::collections::BTreeSet<&'static str>,
        threads: Vec<Value>,
    }

    let mut grouped: std::collections::BTreeMap<String, ProjectAcc> =
        std::collections::BTreeMap::new();
    let mut sources: Vec<Value> = Vec::new();

    if wanted.contains("claudeAgent") {
        let dir = home_dir.join(".claude").join("projects");
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for entry in rd.flatten() {
                if !entry.path().is_dir() {
                    continue;
                }
                if let Ok(files) = std::fs::read_dir(entry.path()) {
                    for f in files.flatten() {
                        let fpath = f.path();
                        if fpath.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                            continue;
                        }
                        let mut cwd_opt: Option<String> = None;
                        let mut title_opt: Option<String> = None;
                        if let Ok(file) = std::fs::File::open(&fpath) {
                            use std::io::BufRead;
                            let reader = std::io::BufReader::new(file);
                            for line in reader.lines().take(25).flatten() {
                                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                                    if cwd_opt.is_none() {
                                        if let Some(c) = v.get("cwd").and_then(Value::as_str) {
                                            if !c.trim().is_empty() {
                                                cwd_opt = Some(c.trim().to_string());
                                            }
                                        }
                                    }
                                    if title_opt.is_none() {
                                        if let Some(t) = v
                                            .pointer("/message/content")
                                            .and_then(Value::as_str)
                                            .or_else(|| v.get("summary").and_then(Value::as_str))
                                        {
                                            let trimmed = t.trim();
                                            if !trimmed.is_empty() {
                                                title_opt =
                                                    Some(trimmed.chars().take(80).collect());
                                            }
                                        }
                                    }
                                    if cwd_opt.is_some() && title_opt.is_some() {
                                        break;
                                    }
                                }
                            }
                        }
                        let Some(cwd) = cwd_opt else {
                            continue;
                        };
                        let stem = fpath
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("session");
                        let meta = std::fs::metadata(&fpath).ok();
                        let updated_at =
                            system_time_iso(meta.as_ref().and_then(|m| m.modified().ok()));
                        let created_at = system_time_iso(
                            meta.as_ref()
                                .and_then(|m| m.created().ok().or_else(|| m.modified().ok())),
                        );
                        let norm = normalize_import_workspace_key(&cwd);
                        if norm.is_empty() {
                            continue;
                        }
                        let acc = grouped.entry(norm).or_insert_with(|| ProjectAcc {
                            workspace_root: cwd.clone(),
                            providers: std::collections::BTreeSet::new(),
                            threads: Vec::new(),
                        });
                        acc.providers.insert("claudeAgent");
                        acc.threads.push(json!({
                            "key": format!("claudeAgent:{stem}"),
                            "provider": "claudeAgent",
                            "title": title_opt.unwrap_or_else(|| stem.to_string()),
                            "cwd": cwd,
                            "createdAt": created_at,
                            "updatedAt": updated_at,
                            "archived": false,
                            "alreadyImported": false,
                        }));
                    }
                }
            }
        }
        sources.push(json!({ "provider": "claudeAgent", "error": Value::Null }));
    }

    if wanted.contains("codex") {
        let dir = home_dir.join(".codex").join("sessions");
        if dir.is_dir() {
            for entry in walkdir::WalkDir::new(&dir)
                .max_depth(4)
                .into_iter()
                .flatten()
            {
                let fpath = entry.path();
                if fpath.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                    continue;
                }
                let mut cwd_opt: Option<String> = None;
                let mut title_opt: Option<String> = None;
                if let Ok(file) = std::fs::File::open(fpath) {
                    use std::io::BufRead;
                    let reader = std::io::BufReader::new(file);
                    for line in reader.lines().take(20).flatten() {
                        if let Ok(v) = serde_json::from_str::<Value>(&line) {
                            if cwd_opt.is_none() {
                                if let Some(cwd) = v
                                    .pointer("/payload/cwd")
                                    .or_else(|| v.get("cwd"))
                                    .and_then(Value::as_str)
                                {
                                    if !cwd.trim().is_empty() {
                                        cwd_opt = Some(cwd.trim().to_string());
                                    }
                                }
                            }
                            if title_opt.is_none() {
                                if let Some(t) = v
                                    .pointer("/payload/message")
                                    .or_else(|| v.pointer("/payload/text"))
                                    .and_then(Value::as_str)
                                {
                                    let trimmed = t.trim();
                                    if !trimmed.is_empty() {
                                        title_opt = Some(trimmed.chars().take(80).collect());
                                    }
                                }
                            }
                            if cwd_opt.is_some() && title_opt.is_some() {
                                break;
                            }
                        }
                    }
                }
                let Some(cwd) = cwd_opt else {
                    continue;
                };
                let stem = fpath
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("session");
                let meta = std::fs::metadata(fpath).ok();
                let updated_at = system_time_iso(meta.as_ref().and_then(|m| m.modified().ok()));
                let created_at = system_time_iso(
                    meta.as_ref()
                        .and_then(|m| m.created().ok().or_else(|| m.modified().ok())),
                );
                let norm = normalize_import_workspace_key(&cwd);
                if norm.is_empty() {
                    continue;
                }
                let acc = grouped.entry(norm).or_insert_with(|| ProjectAcc {
                    workspace_root: cwd.clone(),
                    providers: std::collections::BTreeSet::new(),
                    threads: Vec::new(),
                });
                acc.providers.insert("codex");
                acc.threads.push(json!({
                    "key": format!("codex:{stem}"),
                    "provider": "codex",
                    "title": title_opt.unwrap_or_else(|| stem.to_string()),
                    "cwd": cwd,
                    "createdAt": created_at,
                    "updatedAt": updated_at,
                    "archived": false,
                    "alreadyImported": false,
                }));
            }
        }
        sources.push(json!({ "provider": "codex", "error": Value::Null }));
    }

    let projects: Vec<Value> = grouped
        .into_iter()
        .map(|(norm_key, acc)| {
            let name = Path::new(&acc.workspace_root)
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&acc.workspace_root)
                .to_string();
            let existing_id = existing_projects
                .get(&norm_key)
                .cloned()
                .map(Value::String)
                .unwrap_or(Value::Null);
            let provs: Vec<&str> = acc.providers.into_iter().collect();
            json!({
                "key": acc.workspace_root,
                "title": name,
                "workspaceRoot": acc.workspace_root,
                "directoryExists": Path::new(&acc.workspace_root).is_dir(),
                "existingProjectId": existing_id,
                "providers": provs,
                "threads": acc.threads,
            })
        })
        .collect();

    (projects, sources)
}

#[cfg(test)]
mod assistant_segment_tests {
    use super::*;

    #[test]
    fn text_after_a_tool_call_becomes_a_new_message() {
        let mut seg = AssistantSegment::new("msg-1", "t0");
        let mut acc = String::new();
        // First text is stamped when it starts, not when the turn started.
        assert_eq!(seg.before_text(&mut acc, "t1"), None);
        assert_eq!(seg.created_at, "t1");
        acc.push_str("I'll check the file.");
        assert_eq!(seg.before_text(&mut acc, "t2"), None);
        acc.push_str(" Still same segment.");

        seg.mark_break();
        let sealed = seg
            .before_text(&mut acc, "t3")
            .expect("previous segment sealed");
        assert_eq!(sealed.msg_id, "msg-1");
        assert_eq!(sealed.created_at, "t1");
        assert_eq!(sealed.text, "I'll check the file. Still same segment.");
        assert!(acc.is_empty());
        assert_ne!(seg.msg_id, "msg-1");
        assert_eq!(seg.created_at, "t3");
        assert!(seg.sealed_any);
    }

    #[test]
    fn a_break_before_any_text_does_not_seal_an_empty_message() {
        let mut seg = AssistantSegment::new("msg-1", "t0");
        let mut acc = String::new();
        seg.mark_break();
        assert_eq!(seg.before_text(&mut acc, "t1"), None);
        assert_eq!(seg.msg_id, "msg-1");
        assert!(!seg.sealed_any);
    }
}

#[cfg(test)]
mod reasoning_tracker_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn coalesces_chunks_into_one_stable_row_per_block() {
        let mut tracker = ReasoningTracker::new("thread-1", "turn-1");
        let t0 = Instant::now();
        let first = tracker
            .push("Let me ", "2026-01-01T00:00:00.000Z", t0)
            .expect("first preview");
        assert_eq!(first.id, "provider-reasoning:thread-1:turn-1:reasoning-1");
        assert_eq!(first.payload["status"], "inProgress");
        assert_eq!(first.payload["detail"], "Let me");
        assert_eq!(first.payload["data"]["toolCallId"], "turn-1:reasoning-1");

        // Inside the 250ms window chunks are buffered, not published.
        assert!(tracker
            .push("think.", "later", t0 + Duration::from_millis(10))
            .is_none());
        let preview = tracker
            .push(" More.", "later", t0 + Duration::from_millis(300))
            .expect("throttled preview");
        assert_eq!(preview.id, first.id);
        assert_eq!(preview.created_at, "2026-01-01T00:00:00.000Z");
        assert_eq!(preview.payload["detail"], "Let me think. More.");

        let settled = tracker.settle("completed").expect("settled row");
        assert_eq!(settled.id, first.id);
        assert_eq!(settled.payload["status"], "completed");
        assert_eq!(settled.payload["detail"], "Let me think. More.");
        assert!(tracker.settle("completed").is_none());

        let next = tracker
            .push("Second block", "t2", t0 + Duration::from_millis(400))
            .unwrap();
        assert_eq!(next.id, "provider-reasoning:thread-1:turn-1:reasoning-2");
        assert_eq!(
            tracker.settle("failed").unwrap().payload["status"],
            "failed"
        );
    }

    #[test]
    fn hides_empty_and_comment_only_thinking() {
        let mut tracker = ReasoningTracker::new("t", "u");
        let now = Instant::now();
        assert!(tracker.push("", "c", now).is_none());
        assert!(tracker.push("  \n", "c", now).is_none());
        assert!(tracker
            .push("<!-- signature -->", "c", now + Duration::from_secs(1))
            .is_none());
        assert!(tracker.settle("completed").is_none());
        assert_eq!(
            readable_reasoning_detail("<!-- a --> real"),
            Some("<!-- a --> real")
        );
        assert_eq!(readable_reasoning_detail("<!-- open"), Some("<!-- open"));
    }

    #[test]
    fn truncates_long_detail_on_char_boundaries() {
        let mut tracker = ReasoningTracker::new("t", "u");
        let long = "é".repeat(MAX_REASONING_DETAIL_CHARS + 50);
        tracker.push(&long, "c", Instant::now());
        let row = tracker.settle("completed").unwrap();
        let detail = row.payload["detail"].as_str().unwrap();
        assert_eq!(detail.chars().count(), MAX_REASONING_DETAIL_CHARS);
        assert!(detail.ends_with("..."));
    }
}

#[cfg(test)]
mod spawn_env_tests {
    use super::*;

    #[cfg(windows)]
    #[tokio::test]
    async fn batch_provider_accepts_quoted_config_under_a_spaced_path() {
        let shim = std::env::temp_dir().join(format!("Saint Codex {}.cmd", uuid::Uuid::new_v4()));
        std::fs::write(&shim, "@echo %3\r\n").unwrap();
        let result = build_spawn_command(&shim)
            .args([
                "-c",
                r#"mcp_servers.test.url="http://127.0.0.1""#,
                "app-server",
            ])
            .output()
            .await;
        std::fs::remove_file(shim).unwrap();
        let output = result.unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "app-server");
    }

    #[test]
    fn agent_processes_do_not_inherit_server_tokens() {
        std::env::set_var("SAINT_SPAWN_ENV_TEST_TOKEN", "secret");
        std::env::set_var("SAINT_GITLAB_SHIM_SPAWN_ENV_TEST", "kept");
        let cmd = build_spawn_command(Path::new("provider-cli"));
        let envs: Vec<_> = cmd.as_std().get_envs().collect();
        let removed = |key: &str| envs.iter().any(|(k, v)| *k == key && v.is_none());
        assert!(removed("SAINT_SPAWN_ENV_TEST_TOKEN"));
        assert!(!removed("SAINT_GITLAB_SHIM_SPAWN_ENV_TEST"));
        assert!(!removed("PATH"));
        std::env::remove_var("SAINT_SPAWN_ENV_TEST_TOKEN");
        std::env::remove_var("SAINT_GITLAB_SHIM_SPAWN_ENV_TEST");
    }
}
