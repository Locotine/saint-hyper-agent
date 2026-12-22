//! Native Rust provider session runtime:
//! - Per-thread turn queue, live steering, interactive approval & user-input broker
//! - Shared ACP stdio JSON-RPC runner (`antigravity`, `cursor`, `devin`, `droid`, `grok`, `omp`)
//! - Codex `app-server` JSON-RPC stdio client (live streaming, `turn/steer`, `turn/interrupt`,
//!   approvals, user-input, and `account/rateLimits/read`)
//! - Claude process environment sanitization (`claudeProcessEnv.ts` parity)
//! - Non-destructive git turn checkpoints (`refs/saint/checkpoints/<base64url thread>/turn/<n>`)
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

use crate::provider_requests as requests;
use crate::rpc::orchestration::native_subagents::{
    handle_codex_child_notification, ChildConversationStreams, CodexConversationRouter,
    CodexNotificationTarget, NativeSubagentMaterializer,
};
use crate::AppState;

// ---------------------------------------------------------------------------
// Per-Thread Turn Queue, Steer & Interactive Approval/User-Input Runtime
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct QueuedTurnItem {
    pub additional_directories: Vec<String>,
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
    /// Who sent the queued message; its promotion's `thread.turn-start-requested` carries it.
    pub dispatch_origin: Option<String>,
    /// The proposed plan the turn implements.
    pub source_proposed_plan: Option<Value>,
}

pub struct ActiveTurnControl {
    pub turn_id: String,
    pub cancel_tx: Option<oneshot::Sender<()>>,
    pub steer_tx: Option<mpsc::UnboundedSender<String>>,
    /// Open approvals by id, with their canonical request type.
    approvals: HashMap<String, (oneshot::Sender<String>, &'static str)>,
    user_inputs: HashMap<String, oneshot::Sender<Value>>,
}

#[allow(clippy::too_many_arguments)]
fn record_interaction(
    state: &AppState,
    thread: &str,
    turn: &str,
    kind: &str,
    request: &str,
    status: &str,
    decision: Option<&str>,
    command: Option<&str>,
) -> bool {
    let Some(db) = state.db.as_ref().and_then(|db| db.lock().ok()) else {
        tracing::error!("Pending request database unavailable");
        return false;
    };
    db.record_interaction(thread, turn, kind, request, status, decision, command)
        .inspect_err(|error| tracing::error!(%error, "Failed to persist pending request"))
        .unwrap_or(false)
}

pub(crate) fn settle_response(
    state: &AppState,
    thread: &str,
    turn: &str,
    kind: &str,
    request: Option<&str>,
    sent: Result<(), String>,
) -> Result<(), String> {
    if let Some(id) = request {
        let saved = record_interaction(
            state,
            thread,
            turn,
            kind,
            id,
            if sent.is_ok() {
                "confirmed"
            } else {
                "uncertain"
            },
            None,
            None,
        );
        if !saved && sent.is_ok() {
            return Err("Failed to confirm provider response".into());
        }
    }
    sent
}

/// Publishes that a request closed without an answer: an approval when it has a request type,
/// else a question.
fn emit_withdrawn(
    state: &AppState,
    thread_id: &str,
    turn_id: &str,
    request_id: &str,
    request_type: Option<&str>,
) {
    let (tone, kind, summary, payload) = match request_type {
        Some(request_type) => (
            "approval",
            "approval.resolved",
            "Approval resolved",
            requests::approval_resolved(request_id, request_type, "cancel"),
        ),
        None => (
            "info",
            "user-input.resolved",
            "User input submitted",
            requests::user_input_resolved(request_id, &json!({})),
        ),
    };
    crate::rpc::orchestration::emit_activity(
        state, thread_id, turn_id, tone, kind, summary, payload,
    );
}

impl ActiveTurnControl {
    fn close_pending(mut self, state: &AppState, thread_id: &str) {
        if let Some(db) = state.db.as_ref().and_then(|db| db.lock().ok()) {
            if let Err(error) = db.close_interactions(Some((thread_id, &self.turn_id))) {
                tracing::error!(%error, "Failed to close pending interactions");
            }
        }
        // Nobody can answer these any more, so their cards have to close.
        for (request_id, (tx, request_type)) in self.approvals.drain() {
            emit_withdrawn(state, thread_id, &self.turn_id, &request_id, Some(request_type));
            let _ = tx.send("cancel".to_string());
        }
        for (request_id, _) in self.user_inputs.drain() {
            emit_withdrawn(state, thread_id, &self.turn_id, &request_id, None);
        }
    }
}

#[derive(Default)]
pub struct ThreadTurnRuntime {
    active_turns: Mutex<HashMap<String, ActiveTurnControl>>,
    queued_turns: Mutex<HashMap<String, VecDeque<QueuedTurnItem>>>,
    /// Codex threads whose user allowed commands and file changes for the session: the runtime
    /// mode it was allowed in and when it was last used. Codex runs one process per turn, so
    /// its own memory of the answer ends with the turn.
    session_grants: std::sync::Mutex<HashMap<String, (String, std::time::Instant)>>,
}

/// How long an unused session-wide approval lasts, like an idle provider session.
const SESSION_GRANT_IDLE: Duration = Duration::from_secs(30 * 60);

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

    fn grant_session(&self, thread_id: &str, runtime_mode: &str) {
        if let Ok(mut grants) = self.session_grants.lock() {
            let grant = (runtime_mode.to_string(), std::time::Instant::now());
            grants.insert(thread_id.to_string(), grant);
        }
    }

    /// Whether the session-wide approval still holds. Another runtime mode ends it.
    fn use_session_grant(&self, thread_id: &str, runtime_mode: &str) -> bool {
        let Ok(mut grants) = self.session_grants.lock() else {
            return false;
        };
        let Some((mode, used)) = grants.get_mut(thread_id) else {
            return false;
        };
        let holds = mode == runtime_mode && used.elapsed() < SESSION_GRANT_IDLE;
        if holds {
            *used = std::time::Instant::now();
        } else {
            grants.remove(thread_id);
        }
        holds
    }

    pub(crate) fn revoke_session_grant(&self, thread_id: &str) {
        if let Ok(mut grants) = self.session_grants.lock() {
            grants.remove(thread_id);
        }
    }

    pub(crate) async fn active_thread_ids(&self) -> std::collections::HashSet<String> {
        self.active_turns.lock().await.keys().cloned().collect()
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
        state: &AppState,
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
                approvals: HashMap::new(),
                user_inputs: HashMap::new(),
            },
        ) {
            if let Some(tx) = prev.cancel_tx.take() {
                let _ = tx.send(());
            }
            prev.close_pending(state, thread_id);
        }
        state.keep_awake.set_busy(true);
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

    pub async fn finish_active_turn(&self, state: &AppState, thread_id: &str, turn_id: &str) {
        let mut turns = self.active_turns.lock().await;
        if turns
            .get(thread_id)
            .is_some_and(|turn| turn.turn_id == turn_id)
        {
            if let Some(turn) = turns.remove(thread_id) {
                turn.close_pending(state, thread_id);
                state.keep_awake.set_busy(!turns.is_empty());
            }
        }
    }

    pub async fn cancel_matching_turn(
        &self,
        state: &AppState,
        thread_id: &str,
        expected: Option<&str>,
    ) -> bool {
        let mut turns = self.active_turns.lock().await;
        if expected.is_some() && turns.get(thread_id).map(|turn| turn.turn_id.as_str()) != expected
        {
            return false;
        }
        let Some(mut turn) = turns.remove(thread_id) else {
            return false;
        };
        if let Some(tx) = turn.cancel_tx.take() {
            let _ = tx.send(());
        }
        turn.close_pending(state, thread_id);
        state.keep_awake.set_busy(!turns.is_empty());
        true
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
        turn_id: &str,
        request_id: &str,
        request_type: &'static str,
    ) -> Option<oneshot::Receiver<String>> {
        let mut turns = self.active_turns.lock().await;
        let turn = turns
            .get_mut(thread_id)
            .filter(|turn| turn.turn_id == turn_id)?;
        if !record_interaction(
            state, thread_id, turn_id, "approval", request_id, "pending", None, None,
        ) {
            return None;
        }
        let (tx, rx) = oneshot::channel();
        turn.approvals
            .insert(request_id.to_string(), (tx, request_type));
        Some(rx)
    }

    pub async fn resolve_pending_approval(
        &self,
        state: &AppState,
        thread_id: &str,
        request_id: &str,
        decision: &str,
        command: Option<&str>,
    ) -> bool {
        let mut turns = self.active_turns.lock().await;
        let Some(turn) = turns.get_mut(thread_id) else {
            return false;
        };
        let std::collections::hash_map::Entry::Occupied(entry) =
            turn.approvals.entry(request_id.to_string())
        else {
            return false;
        };
        if !record_interaction(
            state,
            thread_id,
            &turn.turn_id,
            "approval",
            request_id,
            "responding",
            Some(decision),
            command,
        ) {
            return false;
        }
        if entry.remove().0.send(decision.to_string()).is_err() {
            record_interaction(
                state,
                thread_id,
                &turn.turn_id,
                "approval",
                request_id,
                "uncertain",
                None,
                None,
            );
            return false;
        }
        true
    }

    /// Closes a request its provider no longer wants answered.
    pub(crate) async fn withdraw_pending(
        &self,
        state: &AppState,
        thread_id: &str,
        request_id: &str,
    ) {
        let mut turns = self.active_turns.lock().await;
        let Some(turn) = turns.get_mut(thread_id) else {
            return;
        };
        let request_type = turn.approvals.remove(request_id).map(|(_, kind)| kind);
        if request_type.is_none() && turn.user_inputs.remove(request_id).is_none() {
            return;
        }
        let kind = if request_type.is_some() {
            "approval"
        } else {
            "userInput"
        };
        let decision = request_type.map(|_| "cancel");
        for (status, decision) in [("responding", decision), ("confirmed", None)] {
            record_interaction(
                state, thread_id, &turn.turn_id, kind, request_id, status, decision, None,
            );
        }
        emit_withdrawn(state, thread_id, &turn.turn_id, request_id, request_type);
    }

    pub async fn register_pending_user_input(
        &self,
        state: &AppState,
        thread_id: &str,
        turn_id: &str,
        request_id: &str,
    ) -> Option<oneshot::Receiver<Value>> {
        let mut turns = self.active_turns.lock().await;
        let turn = turns
            .get_mut(thread_id)
            .filter(|turn| turn.turn_id == turn_id)?;
        if !record_interaction(
            state,
            thread_id,
            turn_id,
            "userInput",
            request_id,
            "pending",
            None,
            None,
        ) {
            return None;
        }
        let (tx, rx) = oneshot::channel();
        turn.user_inputs.insert(request_id.to_string(), tx);
        Some(rx)
    }

    pub async fn resolve_pending_user_input(
        &self,
        state: &AppState,
        thread_id: &str,
        request_id: &str,
        answers: Value,
        command: Option<&str>,
    ) -> bool {
        let mut turns = self.active_turns.lock().await;
        let Some(turn) = turns.get_mut(thread_id) else {
            return false;
        };
        let std::collections::hash_map::Entry::Occupied(entry) =
            turn.user_inputs.entry(request_id.to_string())
        else {
            return false;
        };
        if !record_interaction(
            state,
            thread_id,
            &turn.turn_id,
            "userInput",
            request_id,
            "responding",
            None,
            command,
        ) {
            return false;
        }
        if entry.remove().send(answers).is_err() {
            record_interaction(
                state,
                thread_id,
                &turn.turn_id,
                "userInput",
                request_id,
                "uncertain",
                None,
                None,
            );
            return false;
        }
        true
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
// Non-Destructive Git Turn Checkpoints (`refs/saint/checkpoints/<base64url thread>/turn/<n>`)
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

/// TypeScript `checkpointRefForThreadTurn`: the thread ID as unpadded base64url, so refs
/// made by either server for one thread share a family and stay valid ref names.
fn checkpoint_ref_for_thread_turn(thread_id: &str, turn_count: i64) -> String {
    use base64::Engine as _;
    let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(thread_id);
    format!("refs/saint/checkpoints/{token}/turn/{turn_count}")
}

/// Layout used before [`checkpoint_ref_for_thread_turn`]; read only, never written.
fn legacy_checkpoint_ref_for_thread_turn(thread_id: &str, turn_count: i64) -> String {
    let segment: String = thread_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("refs/saint/checkpoints/{segment}/{turn_count}")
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

    let ref_name = checkpoint_ref_for_thread_turn(thread_id, turn_count);
    let upd = git_cmd_no_window(cwd)
        .args(["update-ref", &ref_name, &commit_sha])
        .output()
        .ok()?;
    if !upd.status.success() {
        return None;
    }

    // Collect changed file summary relative to HEAD (or previous checkpoint).
    let prev_ref = if turn_count > 1 {
        let current = checkpoint_ref_for_thread_turn(thread_id, turn_count - 1);
        // A thread checkpointed before refs followed the TypeScript layout keeps its
        // earlier turns under `<sanitized thread>/<n>`.
        let legacy = legacy_checkpoint_ref_for_thread_turn(thread_id, turn_count - 1);
        let exists = |name: &str| {
            git_cmd_no_window(cwd)
                .args(["rev-parse", "--verify", "--quiet", name])
                .output()
                .is_ok_and(|o| o.status.success())
        };
        if !exists(&current) && exists(&legacy) {
            legacy
        } else {
            current
        }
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
    pub additional_directories: &'a [String],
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
    pub connectors: &'a [(String, String)],
}

pub enum AcpTurnOutcome {
    Completed,
    Interrupted,
    FallbackToCli(String),
    Failed(String),
}

fn acp_permission_outcome(decision: &str, options: &[Value]) -> Value {
    let kinds = match decision {
        "acceptForSession" => ["allow_always", "allow_once"],
        "accept" => ["allow_once", "allow_always"],
        "decline" => ["reject_once", "reject_always"],
        _ => return json!({"outcome":"cancelled"}),
    };
    for kind in kinds {
        if let Some(id) = options
            .iter()
            .find(|o| o["kind"] == kind)
            .and_then(|o| o["optionId"].as_str())
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            return json!({"outcome":"selected","optionId":id});
        }
    }
    json!({"outcome":"cancelled"})
}

#[test]
fn acp_respects_permission_scope() {
    let options = [
        json!({"kind":"allow_always","optionId":"all"}),
        json!({"kind":"allow_once","optionId":" once "}),
    ];
    assert_eq!(
        acp_permission_outcome("accept", &options)["optionId"],
        "once"
    );
    assert_eq!(
        acp_permission_outcome("acceptForSession", &options)["optionId"],
        "all"
    );
    for decision in ["decline", "cancel"] {
        assert_eq!(
            acp_permission_outcome(decision, &options),
            json!({"outcome":"cancelled"})
        );
    }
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
                "clientCapabilities": if params.additional_directories.is_empty() { json!({}) } else { json!({"sessionCapabilities":{"additionalDirectories":{}}}) },
                "clientInfo": { "name": "saint", "version": env!("CARGO_PKG_VERSION") }
            }
        }),
    )
    .await
    {
        let _ = child.kill().await;
        return AcpTurnOutcome::FallbackToCli(e);
    }

    // The Saint server entry depends on the agent's `mcpCapabilities.http`, read from its
    // `initialize` answer below.
    let mut session_params = json!({"cwd": cwd_str, "mcpServers": []});
    if !params.additional_directories.is_empty() {
        session_params["additionalDirectories"] = json!(params.additional_directories);
    }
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
    let mut tool_calls = crate::tool_rows::AcpCalls::default();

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
                                    let request = val.get("params").cloned().unwrap_or(Value::Null);
                                    let request_type = requests::acp_request_type(
                                        request.pointer("/toolCall/kind").and_then(Value::as_str),
                                    );
                                    let mut answered: Option<String> = None;
                                    let approval_req_id = format!("apr-{}", Uuid::new_v4());
                                    let outcome = if params.runtime_mode == "approval-required" {
                                        let title = val
                                            .pointer("/params/toolCall/title")
                                            .and_then(Value::as_str)
                                            .unwrap_or("Tool approval requested");
                                        let Some(rx) = params
                                            .state
                                            .turn_runtime
                                            .register_pending_approval(
                                                params.state,
                                                params.thread_id,
                                                params.turn_id,
                                                &approval_req_id,
                                                request_type,
                                            )
                                            .await else {
                                                let _ = child.kill().await;
                                                return AcpTurnOutcome::Interrupted;
                                            };
                                        emit_act(
                                            params.state,
                                            params.thread_id,
                                            params.turn_id,
                                            "approval",
                                            "approval.requested",
                                            title,
                                            requests::approval_requested(
                                                &approval_req_id,
                                                request_type,
                                                Some(&requests::acp_request_detail(&request)),
                                                &request,
                                            ),
                                        );
                                        let decision = tokio::select! {
                                            // Cancelling also answers the request with "cancel".
                                            biased;
                                            _ = &mut *cancel_rx => {
                                                let _ = child.kill().await;
                                                return AcpTurnOutcome::Interrupted;
                                            }
                                            res = rx => res.unwrap_or_else(|_| "decline".to_string()),
                                        };
                                        let outcome = acp_permission_outcome(&decision, &options);
                                        answered = Some(decision);
                                        outcome
                                    } else {
                                        acp_permission_outcome("accept", &options)
                                    };

                                    let sent = send_rpc(&mut stdin, json!({
                                        "jsonrpc": "2.0",
                                        "id": req_id,
                                        "result": {
                                            "outcome": outcome
                                        }
                                    })).await;
                                    if let Err(error) = settle_response(
                                        params.state, params.thread_id, params.turn_id, "approval",
                                        (params.runtime_mode == "approval-required").then_some(approval_req_id.as_str()), sent,
                                    ) {
                                        let _ = child.kill().await;
                                        return AcpTurnOutcome::Failed(error);
                                    }
                                    if let Some(decision) = answered {
                                        emit_act(
                                            params.state,
                                            params.thread_id,
                                            params.turn_id,
                                            "approval",
                                            "approval.resolved",
                                            "Approval resolved",
                                            requests::approval_resolved(&approval_req_id, request_type, &decision),
                                        );
                                    }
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
                                        if let Some(row) = tool_calls.on_update(update, std::time::Instant::now()) {
                                            emit_act(
                                                params.state,
                                                params.thread_id,
                                                params.turn_id,
                                                "tool",
                                                row.kind,
                                                &row.summary,
                                                row.payload,
                                            );
                                        }
                                    }
                                    "plan" => {
                                        if let Some(tasks) = crate::task_lists::from_acp_plan(update) {
                                            crate::rpc::orchestration::emit_tasks(
                                                params.state, params.thread_id, params.turn_id, tasks,
                                            );
                                        }
                                    }
                                    "usage_update" => {
                                        // TypeScript records Saint's snapshot shape, not ACP's.
                                        let payload = crate::token_usage::acp_usage_snapshot(update)
                                            .and_then(|usage| {
                                                crate::token_usage::context_window_payload(
                                                    usage,
                                                    params.provider,
                                                    session_id.as_deref(),
                                                )
                                            });
                                        if let Some(payload) = payload {
                                            emit_act(
                                                params.state,
                                                params.thread_id,
                                                params.turn_id,
                                                "info",
                                                "context-window.updated",
                                                "Context usage updated",
                                                payload,
                                            );
                                        }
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
                                    "params": session_params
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
                            if let (Some(url), Some(token)) =
                                (params.fast_tools_mcp_url, params.fast_tools_mcp_token)
                            {
                                let supports_http = val
                                    .pointer("/result/agentCapabilities/mcpCapabilities/http")
                                    == Some(&json!(true));
                                session_params["mcpServers"] =
                                    crate::gateway_stdio_proxy::acp_saint_mcp_servers(
                                        url,
                                        token,
                                        params.connectors,
                                        supports_http,
                                    );
                            }
                            let supports_resume = val
                                .pointer("/result/agentCapabilities/sessionCapabilities/resume")
                                .is_some_and(|v| !v.is_null());
                            let sid_req = next_id;
                            next_id += 1;
                            session_req_id = Some(sid_req);
                            let send_res = if let Some(rid) = params.resume_id {
                                let mut resume_params = session_params.clone();
                                resume_params["sessionId"] = json!(rid);
                                if supports_resume {
                                    send_rpc(&mut stdin, json!({
                                        "jsonrpc": "2.0",
                                        "id": sid_req,
                                        "method": "session/resume",
                                        "params": resume_params
                                    })).await
                                } else {
                                    suppress_load_replay = true;
                                    send_rpc(&mut stdin, json!({
                                        "jsonrpc": "2.0",
                                        "id": sid_req,
                                        "method": "session/load",
                                        "params": resume_params
                                    })).await
                                }
                            } else {
                                send_rpc(&mut stdin, json!({
                                    "jsonrpc": "2.0",
                                    "id": sid_req,
                                    "method": "session/new",
                                    "params": session_params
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
    pub additional_directories: &'a [String],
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
    pub plan_mode: bool,
    pub resume_id: Option<&'a str>,
    pub prompt: &'a str,
    pub image_attachments: &'a [(PathBuf, String)],
    pub fast_tools_mcp_url: Option<&'a str>,
    pub fast_tools_mcp_token: Option<&'a str>,
    pub connectors: &'a [(String, String)],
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
pub(crate) async fn run_codex_app_server_turn<FDelta, FAct, FReason, FSeal>(
    params: &CodexAppServerTurnParams<'_>,
    cancel_rx: &mut oneshot::Receiver<()>,
    steer_rx: &mut mpsc::UnboundedReceiver<String>,
    accumulated_text: &mut String,
    observed_resume_id: &mut Option<String>,
    reasoning: &mut ReasoningTracker,
    segment: &mut AssistantSegment,
    subagents: &mut NativeSubagentMaterializer,
    child_streams: &mut ChildConversationStreams,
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
    let mut generated_images: Vec<String> = Vec::new();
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
                "mcp_servers.saint.url={}",
                serde_json::to_string(url).unwrap_or_default()
            ),
            "-c",
            "mcp_servers.saint.bearer_token_env_var=\"SAINT_AGENT_GATEWAY_TOKEN\"",
        ]);
        cmd.env(crate::rpc::server_and_provider::mcp::CODEX_GATEWAY_TOKEN_ENV, token);
        crate::rpc::server_and_provider::mcp::configure_codex(&mut cmd, params.connectors);
        let codex_home = params
            .codex_home
            .clone()
            .or_else(|| std::env::var_os("CODEX_HOME").map(PathBuf::from))
            .unwrap_or_else(|| params.state.config.home_dir.join(".codex"));
        crate::rpc::server_and_provider::mcp::exclude_gateway_token_from_codex_shells(
            &mut cmd,
            &codex_home,
        );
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
    // Sub-agent conversations the root conversation launches write to their own child threads.
    let mut conversation_router = CodexConversationRouter::default();
    let mut plan_draft = crate::codex_notices::PlanDraft::default();
    let mut last_rate_limits: Option<Value> = None;
    let mut steer_req_ids: HashSet<u64> = HashSet::new();
    // The gateway authorizes the calls of an active group's coordinator itself.
    let saint_tools_allowed = !params.plan_mode
        && params.state.db.as_ref().and_then(|db| db.lock().ok()).is_some_and(|db| {
            db.is_active_project_agent_coordinator(params.thread_id)
                .unwrap_or(false)
        });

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
                        steer_req_ids.insert(s_id);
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
                            // Notifications of a child conversation go to its child thread, and
                            // its lifecycle (a child `turn/completed`) never ends this turn.
                            // Server requests (approvals, user input) stay on this thread.
                            if rpc_id.is_none() {
                                let notification_params = val.get("params").cloned().unwrap_or(Value::Null);
                                match conversation_router.route(
                                    params.state,
                                    subagents,
                                    method,
                                    &notification_params,
                                    turn_start_req_id.is_some(),
                                ) {
                                    CodexNotificationTarget::Parent => {}
                                    CodexNotificationTarget::Drop => continue,
                                    CodexNotificationTarget::Child { thread_id: child_thread_id, .. } => {
                                        handle_codex_child_notification(
                                            params.state,
                                            subagents,
                                            child_streams,
                                            &child_thread_id,
                                            method,
                                            &notification_params,
                                            emit_delta,
                                            emit_act,
                                            emit_reasoning,
                                            seal_message,
                                        );
                                        continue;
                                    }
                                }
                            }
                            if rpc_id.is_none() {
                                if let Some(plan) = plan_draft.on_notification(method, &val["params"]) {
                                    crate::proposed_plans::propose(params.state, params.thread_id, params.turn_id, &plan);
                                }
                                if let Some((tone, kind, summary, payload)) = crate::codex_notices::notice(method, &val["params"]) {
                                    // Codex repeats unchanged limits with every request.
                                    let repeated = kind == "account.rate-limits.updated"
                                        && last_rate_limits.replace(payload.clone()).as_ref() == Some(&payload);
                                    if !repeated {
                                        emit_act(params.state, params.thread_id, params.turn_id, tone, kind, &summary, payload);
                                    }
                                }
                            }
                            match method {
                                "item/commandExecution/requestApproval"
                                | "item/fileChange/requestApproval"
                                | "item/fileRead/requestApproval"
                                | "item/permissions/requestApproval"
                                | "mcpServer/elicitation/request" => {
                                    if let Some(id_val) = rpc_id {
                                        let request = val.get("params").cloned().unwrap_or(Value::Null);
                                        if method == requests::ELICITATION && !requests::is_mcp_tool_approval(&request) {
                                            // A form or URL prompt, which no card can show.
                                            let _ = send_rpc(&mut stdin, json!({
                                                "jsonrpc": "2.0",
                                                "id": id_val,
                                                "result": requests::codex_approval_result(method, &request, "cancel"),
                                            })).await;
                                            emit_act(
                                                params.state,
                                                params.thread_id,
                                                params.turn_id,
                                                "error",
                                                "runtime.error",
                                                "Saint declined an MCP elicitation it cannot render yet.",
                                                json!({ "provider": "codex" }),
                                            );
                                            continue;
                                        }
                                        let request_type = requests::codex_request_type(method);
                                        let req_id = format!("apr-{}", Uuid::new_v4());
                                        let unasked = params.runtime_mode == "full-access"
                                            || (saint_tools_allowed && requests::is_saint_tool_approval(method, &request))
                                            || (requests::widens_session(request_type)
                                                && params.state.turn_runtime.use_session_grant(params.thread_id, params.runtime_mode));
                                        let decision = if unasked {
                                            "accept".to_string()
                                        } else {
                                            let Some(rx) = params
                                                .state
                                                .turn_runtime
                                                .register_pending_approval(params.state, params.thread_id, params.turn_id, &req_id, request_type)
                                                .await else {
                                                    let _ = child.kill().await;
                                                    return CodexTurnOutcome::Interrupted;
                                                };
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
                                                requests::approval_requested(
                                                    &req_id,
                                                    request_type,
                                                    requests::codex_request_detail(&request).as_deref(),
                                                    &request,
                                                ),
                                            );
                                            tokio::select! {
                                                // Cancelling also answers the request with "cancel".
                                                biased;
                                                _ = &mut *cancel_rx => {
                                                    let _ = child.kill().await;
                                                    return CodexTurnOutcome::Interrupted;
                                                }
                                                res = rx => res.unwrap_or_else(|_| "decline".to_string()),
                                            }
                                        };
                                        let result_body = requests::codex_approval_result(method, &request, &decision);
                                        let sent = send_rpc(&mut stdin, json!({
                                            "jsonrpc": "2.0",
                                            "id": id_val,
                                            "result": result_body,
                                        })).await;
                                        if let Err(error) = settle_response(
                                            params.state, params.thread_id, params.turn_id, "approval",
                                            (!unasked).then_some(req_id.as_str()), sent,
                                        ) {
                                            let _=child.kill().await;
                                            return CodexTurnOutcome::Failed(error);
                                        }
                                        if decision == "acceptForSession" && requests::widens_session(request_type) {
                                            params.state.turn_runtime.grant_session(params.thread_id, params.runtime_mode);
                                        }
                                        if !unasked {
                                            emit_act(
                                                params.state,
                                                params.thread_id,
                                                params.turn_id,
                                                "approval",
                                                "approval.resolved",
                                                "Approval resolved",
                                                requests::approval_resolved(&req_id, request_type, &decision),
                                            );
                                        }
                                    }
                                }
                                "item/tool/requestUserInput" => {
                                    if let Some(id_val) = rpc_id {
                                        let Some(questions) = requests::codex_questions(&val["params"]) else {
                                            // Codex would wait forever for a question nobody can see.
                                            let _ = send_rpc(&mut stdin, json!({
                                                "jsonrpc": "2.0",
                                                "id": id_val,
                                                "error": {
                                                    "code": -32602,
                                                    "message": "item/tool/requestUserInput did not include a renderable question.",
                                                },
                                            })).await;
                                            emit_act(
                                                params.state,
                                                params.thread_id,
                                                params.turn_id,
                                                "error",
                                                "runtime.error",
                                                "Codex asked a question Saint could not render, so it was declined.",
                                                json!({ "provider": "codex" }),
                                            );
                                            continue;
                                        };
                                        let req_id = format!("uin-{}", Uuid::new_v4());
                                        let Some(rx) = params
                                            .state
                                            .turn_runtime
                                            .register_pending_user_input(params.state, params.thread_id, params.turn_id, &req_id)
                                            .await else {
                                                let _ = child.kill().await;
                                                return CodexTurnOutcome::Interrupted;
                                            };
                                        emit_act(
                                            params.state,
                                            params.thread_id,
                                            params.turn_id,
                                            "approval",
                                            "user-input.requested",
                                            "Codex requested user input",
                                            json!({
                                                "requestId": req_id,
                                                "questions": questions,
                                            }),
                                        );
                                        let answers = tokio::select! {
                                            _ = &mut *cancel_rx => {
                                                let _ = child.kill().await;
                                                return CodexTurnOutcome::Interrupted;
                                            }
                                            res = rx => match res {
                                                Ok(value) => value,
                                                Err(_) => {
                                                    let _ = child.kill().await;
                                                    return CodexTurnOutcome::Interrupted;
                                                }
                                            },
                                        };
                                        let sent = send_rpc(&mut stdin, json!({
                                            "jsonrpc": "2.0",
                                            "id": id_val,
                                            "result": { "answers": answers },
                                        })).await;
                                        if let Err(error) = settle_response(
                                            params.state, params.thread_id, params.turn_id, "userInput",
                                            Some(req_id.as_str()), sent,
                                        ) {
                                            let _=child.kill().await;
                                            return CodexTurnOutcome::Failed(error);
                                        }
                                        emit_act(
                                            params.state,
                                            params.thread_id,
                                            params.turn_id,
                                            "info",
                                            "user-input.resolved",
                                            "User input submitted",
                                            requests::user_input_resolved(&req_id, &answers),
                                        );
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
                                        let completed = method == "item/completed";
                                        if let Some(row) = crate::tool_rows::codex_row(completed, &val["params"]) {
                                            emit_act(
                                                params.state,
                                                params.thread_id,
                                                params.turn_id,
                                                "tool",
                                                row.kind,
                                                &row.summary,
                                                row.payload,
                                            );
                                        }
                                        if completed {
                                            generated_images.extend(
                                                crate::tool_rows::codex_generated_image(item).map(str::to_string),
                                            );
                                        }
                                    }
                                }
                                "thread/tokenUsage/updated" => {
                                    let payload = crate::token_usage::codex_context_window(
                                        &val["params"],
                                        provider_thread_id.as_deref(),
                                    );
                                    if let Some(payload) = payload {
                                        emit_act(
                                            params.state,
                                            params.thread_id,
                                            params.turn_id,
                                            "info",
                                            "context-window.updated",
                                            "Context usage updated",
                                            payload,
                                        );
                                    }
                                }
                                "turn/completed" => {
                                    let status = val
                                        .pointer("/params/turn/status")
                                        .or_else(|| val.pointer("/params/status"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("completed");
                                    let _ = child.kill().await;
                                    if let Some(images) =
                                        crate::tool_rows::generated_images_markdown(&generated_images, accumulated_text)
                                    {
                                        let delta = if accumulated_text.trim().is_empty() {
                                            images
                                        } else {
                                            format!("\n\n{images}")
                                        };
                                        accumulated_text.push_str(&delta);
                                        emit_delta(
                                            params.state,
                                            params.thread_id,
                                            params.turn_id,
                                            &segment.msg_id,
                                            &segment.created_at,
                                            &delta,
                                            accumulated_text,
                                        );
                                    }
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
                                _ => {
                                    if let Some(id_val) = rpc_id {
                                        let _ = send_rpc(&mut stdin, json!({
                                            "jsonrpc": "2.0",
                                            "id": id_val,
                                            "error": {
                                                "code": -32601,
                                                "message": format!("Unsupported server request: {method}"),
                                            },
                                        })).await;
                                    }
                                }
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
                            // A refused steer does not end the turn it was meant for.
                            if resp_id.is_some_and(|id| steer_req_ids.remove(&id)) {
                                emit_act(
                                    params.state,
                                    params.thread_id,
                                    params.turn_id,
                                    "info",
                                    "runtime.warning",
                                    "Runtime warning",
                                    json!({ "message": msg, "detail": msg }),
                                );
                                continue;
                            }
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
                            conversation_router.set_root(&ptid);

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
                            if sandbox == "workspace-write" && !params.additional_directories.is_empty() {
                                turn_params["sandboxPolicy"] = json!({
                                    "type": "workspaceWrite",
                                    "writableRoots": params.additional_directories,
                                });
                            }
                            if let Some(m) = params.model.filter(|m| !m.is_empty() && *m != "default" && *m != "auto") {
                                turn_params["model"] = json!(m);
                            }
                            if let Some(eff) = params.effort.filter(|e| !e.is_empty() && *e != "auto") {
                                turn_params["effort"] = json!(eff);
                            }
                            let mode = crate::codex_notices::collaboration_mode(
                                params.plan_mode,
                                turn_params["model"].as_str(),
                                turn_params["effort"].as_str(),
                                &val["result"],
                            );
                            match mode {
                                Some(mode) => turn_params["collaborationMode"] = mode,
                                None if params.plan_mode => {
                                    let _ = child.kill().await;
                                    return CodexTurnOutcome::Failed(
                                        "This Codex CLI has no plan mode. Update it, then try again.".to_string(),
                                    );
                                }
                                None => {}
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

#[cfg(test)]
mod checkpoint_ref_tests {
    use super::*;

    #[test]
    fn first_turn_after_the_layout_change_diffs_against_the_legacy_ref() {
        let dir = std::env::temp_dir().join(format!("saint-ckpt-legacy-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            let out = git_cmd_no_window(&dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q"]);
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        let head = git(&["rev-parse", "HEAD"]);
        git(&["update-ref", &legacy_checkpoint_ref_for_thread_turn("thread-1", 1), &head]);
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();

        let (name, files) = capture_git_checkpoint(&dir, "thread-1", 2, "turn").unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(name, checkpoint_ref_for_thread_turn("thread-1", 2));
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(files[0]["path"], "a.txt");
    }

    #[test]
    fn checkpoint_refs_match_the_typescript_layout() {
        // Taken from a TypeScript turn-diff payload for the same thread.
        assert_eq!(
            checkpoint_ref_for_thread_turn("flow-b3e3a39d49d2eb4b150ea23099feca50", 1),
            "refs/saint/checkpoints/Zmxvdy1iM2UzYTM5ZDQ5ZDJlYjRiMTUwZWEyMzA5OWZlY2E1MA/turn/1"
        );
        assert_eq!(
            checkpoint_ref_for_thread_turn("a/b c", 12),
            "refs/saint/checkpoints/YS9iIGM/turn/12"
        );
        assert_eq!(
            legacy_checkpoint_ref_for_thread_turn("a/b c", 12),
            "refs/saint/checkpoints/a_b_c/12"
        );
    }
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
            .before_text(&mut acc, "t4")
            .expect("previous segment sealed");
        assert_eq!(sealed.msg_id, "msg-1");
        assert_eq!(sealed.created_at, "t1");
        assert_eq!(sealed.text, "I'll check the file. Still same segment.");
        assert!(acc.is_empty());
        assert_ne!(seg.msg_id, "msg-1");
        assert_eq!(seg.created_at, "t4");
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
