//! Claude Code processes that outlive a turn (TypeScript `ClaudeAdapter.ts`: one query per
//! thread, `ProviderSessionReaper.ts`: idle sessions are stopped after 30 minutes).
//!
//! A turn owns its process outright. When the turn settles cleanly the process is parked: a
//! task keeps reading its output, and the next turn of the thread claims it back, applies the
//! settings that changed through control requests, and writes its prompt. Background tasks go on
//! meanwhile: subagents write to their own threads, and when Claude itself speaks up, to report
//! on a task or to ask for one, that starts a turn. Everything Claude Code
//! fixes at spawn (arguments, environment, working directory, runtime mode) is compared as a
//! fingerprint; when it differs the process is stopped and a new one resumes the conversation.

use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use saint_providers::process_tree::ChildTree;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{mpsc, oneshot, watch},
};
use uuid::Uuid;

use super::{
    claude_compaction::Compactions,
    claude_requests::{self, Asker},
    emit_activity, emit_notice, emit_reasoning_activity,
    native_subagents::{ChildConversationStreams, ClaudeAgentIds, NativeSubagentMaterializer},
    route_claude_line, seal_segment_message, start_woken_turn, claude_hooks,
    turn_tasks::{ClaudeTasks, Outcome, TaskCommand, TaskRequest},
    write_claude_line, FastToolsMcpTurnConfig, LiveTurnRequest,
};
use crate::{
    claude_monitor::MonitorEvents, claude_notices::ClaudeNotices, tool_rows::ClaudeCalls, AppState,
};

/// How long a turn that waits for its background tasks does so after Claude's answer before
/// Claude's input closes, which starts Claude's own limit for them.
pub(super) const BACKGROUND_LIMIT: Duration = Duration::from_secs(10 * 60);
/// TypeScript `ProviderSessionReaper` `DEFAULT_INACTIVITY_THRESHOLD_MS`.
const IDLE_LIMIT: Duration = Duration::from_secs(30 * 60);
/// TypeScript `CLAUDE_INTERRUPT_TIMEOUT` is 10 s, during which the turn still shows as running.
/// Saint kills the process instead once this passes; the conversation resumes from its cursor.
pub(super) const INTERRUPT_TIMEOUT: Duration = Duration::from_secs(3);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);
/// How often a process that wants a turn looks whether the thread is free.
const TURN_RETRY: Duration = Duration::from_millis(100);
const EXIT_TIMEOUT: Duration = Duration::from_secs(5);
const STDERR_LIMIT: usize = 16_384;

// ---------------------------------------------------------------------------
// Selected options
// ---------------------------------------------------------------------------

/// The options of one turn, split by how Claude Code takes them.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct ClaudeOptions {
    /// The API model id (`[1m]` added for an explicit 1M window), or `None` for Claude's default.
    pub model: Option<String>,
    /// `low`..`xhigh`: a setting, so it changes live.
    pub effort_level: Option<String>,
    /// `max` has no setting; it is fixed at spawn.
    pub max_effort: bool,
    pub ultracode: bool,
    pub thinking: Option<bool>,
    pub fast_mode: Option<bool>,
    /// Tokens of an explicit auto-compact window; fixed at spawn.
    pub auto_compact_window: Option<u64>,
    pub permission_mode: &'static str,
}

impl ClaudeOptions {
    pub fn new(
        model: Option<&str>,
        effort: Option<&str>,
        options: Option<&Map<String, Value>>,
        runtime_mode: &str,
        interaction_mode: &str,
    ) -> Self {
        let model = model.filter(|m| !m.is_empty() && *m != "default" && *m != "auto");
        let flag = |key: &str| {
            options
                .and_then(|opts| opts.get(key))
                .and_then(Value::as_bool)
        };
        // `contextWindow` is the persisted field `autoCompactWindow` replaced.
        let window = ["autoCompactWindow", "contextWindow"]
            .iter()
            .find_map(|key| {
                options?
                    .get(*key)?
                    .as_str()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
            })
            .zip(model)
            .and_then(|(value, model)| {
                crate::agent_gateway::claude_auto_compact_window(model, value)
            });
        let ultracode = effort == Some("ultracode");
        Self {
            model: model.map(|m| crate::agent_gateway::claude_api_model_id(m, window)),
            effort_level: match effort {
                Some("ultracode") => Some("xhigh".to_string()),
                Some(level @ ("low" | "medium" | "high" | "xhigh")) => Some(level.to_string()),
                _ => None,
            },
            max_effort: effort == Some("max"),
            ultracode,
            thinking: flag("thinking"),
            fast_mode: flag("fastMode"),
            auto_compact_window: window,
            permission_mode: match (interaction_mode, runtime_mode) {
                ("plan", _) => "plan",
                (_, "full-access") => "bypassPermissions",
                (_, "auto") => "auto",
                _ => "default",
            },
        }
    }

    /// The `--settings` object of a new process (TypeScript `settings` in `startSession`).
    pub fn spawn_settings(&self) -> Value {
        let mut settings = json!({ "autoCompactEnabled": true });
        if let Some(window) = self.auto_compact_window {
            settings["autoCompactWindow"] = json!(window);
        }
        for (key, value) in self.live_settings() {
            if !value.is_null() {
                settings[key] = value;
            }
        }
        settings
    }

    fn live_settings(&self) -> [(&'static str, Value); 4] {
        [
            ("effortLevel", json!(self.effort_level)),
            (
                "ultracode",
                if self.ultracode {
                    json!(true)
                } else {
                    Value::Null
                },
            ),
            ("alwaysThinkingEnabled", json!(self.thinking)),
            ("fastMode", json!(self.fast_mode)),
        ]
    }

    /// The settings to send so a process running with `self` runs with `next`; `null` clears.
    fn changed_settings(&self, next: &Self) -> Option<Value> {
        let changed: Map<String, Value> = self
            .live_settings()
            .into_iter()
            .zip(next.live_settings())
            .filter(|(before, after)| before.1 != after.1)
            .map(|(_, (key, value))| (key.to_string(), value))
            .collect();
        (!changed.is_empty()).then_some(Value::Object(changed))
    }
}

// ---------------------------------------------------------------------------
// What is fixed at spawn
// ---------------------------------------------------------------------------

/// What a process was given that a later turn may need but not have. A process that has more
/// than the turn needs is reused; the gateway grant still limits what the turn may do.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct ClaudeEquipment {
    pub thinking_display: bool,
    pub attachments: bool,
    pub writable: bool,
    pub connectors: Vec<(String, String)>,
}

impl ClaudeEquipment {
    fn covers(&self, needed: &Self) -> bool {
        (self.thinking_display || !needed.thinking_display)
            && (self.attachments || !needed.attachments)
            && (self.writable || !needed.writable)
            && (needed.connectors.is_empty() || self.connectors == needed.connectors)
    }
}

/// Digest of the command without its per-turn parts, plus the options fixed at spawn. A digest,
/// because the environment can hold credentials.
pub(super) fn launch_fingerprint(
    cmd: &Command,
    options: &ClaudeOptions,
    attachments_dir: &Path,
    fixed: &Value,
) -> String {
    let cmd = cmd.as_std();
    let mut hash = Sha256::new();
    let mut part = |bytes: &[u8]| {
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    };
    let program = Path::new(cmd.get_program());
    part(program.as_os_str().as_encoded_bytes());
    // A CLI updated in place is a different program.
    if let Ok(meta) = std::fs::metadata(program) {
        part(format!("{} {:?}", meta.len(), meta.modified().ok()).as_bytes());
    }
    part(
        cmd.get_current_dir()
            .map(|dir| dir.as_os_str().as_encoded_bytes())
            .unwrap_or_default(),
    );
    let mut args = cmd.get_args();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some(
                "--resume"
                | "--mcp-config"
                | "--model"
                | "--settings"
                | "--permission-mode"
                | "--thinking-display"
                | "--append-system-prompt-file",
            ) => {
                args.next();
            }
            Some("--dangerously-skip-permissions" | "--allow-dangerously-skip-permissions") => {}
            Some("--add-dir") => {
                if let Some(dir) = args.next().filter(|dir| Path::new(dir) != attachments_dir) {
                    part(b"--add-dir");
                    part(dir.as_encoded_bytes());
                }
            }
            _ => part(arg.as_encoded_bytes()),
        }
    }
    let mut envs: Vec<_> = cmd.get_envs().collect();
    envs.sort();
    for (key, value) in envs {
        part(key.as_encoded_bytes());
        part(&[u8::from(value.is_some())]);
        part(value.map(|v| v.as_encoded_bytes()).unwrap_or_default());
    }
    part(
        json!([options.auto_compact_window, options.max_effort, fixed])
            .to_string()
            .as_bytes(),
    );
    hex::encode(hash.finalize())
}

// ---------------------------------------------------------------------------
// Answers
// ---------------------------------------------------------------------------

/// The messages of a turn that Claude has not answered yet, by uuid.
#[derive(Debug, Default)]
pub(super) struct Unanswered {
    uuids: Vec<String>,
    /// The ones that wait in Saint's queue until Claude has read them: uuid and message id.
    waiting: Vec<(String, String)>,
}

impl Unanswered {
    /// Takes in a stream-json `user` line that was written to Claude.
    /// `waiting_id` names a message that waits in the queue.
    pub fn sent(&mut self, line: &str, waiting_id: Option<String>) {
        #[derive(serde::Deserialize)]
        struct Sent {
            uuid: String,
        }
        if let Ok(sent) = serde_json::from_str::<Sent>(line.trim()) {
            self.waiting.extend(waiting_id.map(|id| (sent.uuid.clone(), id)));
            self.uuids.push(sent.uuid);
        }
    }

    /// The waiting messages Claude has read, as `line` tells: it announces each one it takes up.
    /// Older CLIs do not, and there an answered message counts as read.
    pub fn read_by(&mut self, line: &Value) -> Vec<String> {
        let named = line["command_uuid"].as_str();
        let taken_up = line["type"] == "command_lifecycle"
            && matches!(line["state"].as_str(), Some("started" | "completed"));
        let answered = line["type"] == "result";
        let uuids = &self.uuids;
        let is_read = |uuid: &String| {
            (taken_up && named == Some(uuid)) || (answered && !uuids.contains(uuid))
        };
        let (read, waiting) = std::mem::take(&mut self.waiting)
            .into_iter()
            .partition::<Vec<_>, _>(|(uuid, _)| is_read(uuid));
        self.waiting = waiting;
        read.into_iter().map(|(_, id)| id).collect()
    }

    /// Whether a `result` answers any of the messages. One result can answer several: Claude
    /// reads a steer between two tool calls and answers it together with the prompt.
    pub fn on_result(&mut self, result: &Value) -> bool {
        let before = self.uuids.len();
        if let Some(named) = result["user_message_uuids"].as_array() {
            self.uuids.retain(|id| !named.iter().any(|named| named == id));
        } else if let Some(named) = result["user_message_uuid"].as_str() {
            self.uuids.retain(|id| id != named);
        } else if matches!(result["origin"]["kind"].as_str(), None | Some("human")) {
            // Failures and older CLIs name no message.
            self.uuids.drain(..before.min(1));
        }
        self.uuids.len() < before
    }

    pub fn is_empty(&self) -> bool {
        self.uuids.is_empty()
    }
}

// ---------------------------------------------------------------------------
// Usage accounting
// ---------------------------------------------------------------------------

/// Token and cost accounting of one process. A `result` reports `modelUsage` and
/// `total_cost_usd` for the whole process, and `usage` for the main loop since the previous
/// result, so a turn is the difference between results (TypeScript `claudeTurnResultUsage`,
/// `ClaudeRequestUsage` and the settlement in `completeTurn`).
#[derive(Debug, Default)]
pub(super) struct ClaudeUsage {
    baseline: Option<Value>,
    /// Claude Code restores a resumed session's totals into the first result of a new process;
    /// that result only sets the baseline.
    resumed: bool,
    /// `message id -> (tokens, cache reads)` counted since the last result.
    requests: HashMap<String, (u64, u64)>,
    previous_requests: HashMap<String, (u64, u64)>,
    /// The model of the main conversation's last response.
    main_model: Option<String>,
    turn: TurnUsage,
}

#[derive(Debug, Default)]
struct TurnUsage {
    result_observed: bool,
    main_loop: u64,
    cache_read: u64,
    models: Map<String, Value>,
    cost: Option<f64>,
    /// The main loop's part of `cost`, an estimate.
    main_cost: Option<f64>,
}

/// The price of tokens, counted in input tokens. Claude models share these ratios, so within one
/// model they split its cost.
fn price_units(input: f64, cache_read: f64, cache_write: f64, output: f64) -> f64 {
    input + 0.1 * cache_read + 1.25 * cache_write + 5.0 * output
}

/// `claude-x[1m]` and `claude-x-20260101` are the model `claude-x`.
fn same_model(a: &str, b: &str) -> bool {
    let bare = |model: &str| model.split('[').next().unwrap_or_default().to_owned();
    let (a, b) = (bare(a), bare(b));
    let (short, long) = if a.len() < b.len() { (a, b) } else { (b, a) };
    let dated = |rest: &str| {
        let date = rest.strip_prefix('-');
        date.is_some_and(|date| date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()))
    };
    long.strip_prefix(&short).is_some_and(|rest| rest.is_empty() || dated(rest))
}

fn count(value: &Value) -> f64 {
    value
        .as_f64()
        .filter(|n| n.is_finite() && *n > 0.0)
        .unwrap_or(0.0)
}

fn tokens(value: &Value) -> u64 {
    count(value).round() as u64
}

fn usage_total(usage: &Value) -> u64 {
    tokens(&usage["input_tokens"])
        + tokens(&usage["cache_creation_input_tokens"])
        + tokens(&usage["cache_read_input_tokens"])
        + tokens(&usage["output_tokens"])
}

impl ClaudeUsage {
    pub fn new(resumed: bool) -> Self {
        Self {
            resumed,
            ..Self::default()
        }
    }

    /// `/clear` keeps the process but restarts its counters.
    pub fn conversation_reset(&mut self) {
        self.baseline = None;
        self.resumed = false;
        self.requests.clear();
        self.previous_requests.clear();
    }

    /// One main-conversation `assistant` line. Later lines of a response repeat its id with
    /// updated output, and lines of an already settled response are its tail.
    pub fn on_assistant(&mut self, line: &Value) {
        let Some(id) = line.pointer("/message/id").and_then(Value::as_str) else {
            return;
        };
        if let Some(model) = line["message"]["model"].as_str() {
            self.main_model = Some(model.to_owned());
        }
        let usage = &line["message"]["usage"];
        let total = usage_total(usage);
        if total == 0 || self.previous_requests.contains_key(id) {
            return;
        }
        let entry = self.requests.entry(id.to_string()).or_default();
        if total > entry.0 {
            entry.0 = total;
            entry.1 = entry
                .1
                .max(tokens(&usage["cache_read_input_tokens"]))
                .min(total);
        }
    }

    fn settle_requests(&mut self) -> (u64, u64) {
        let sums = self
            .requests
            .values()
            .fold((0, 0), |sum, r| (sum.0 + r.0, sum.1 + r.1));
        if !self.requests.is_empty() {
            self.previous_requests = std::mem::take(&mut self.requests);
        }
        sums
    }

    pub fn on_result(&mut self, result: &Value) {
        let (seen, seen_cache) = self.settle_requests();
        let reported = result["usage"]
            .is_object()
            .then(|| usage_total(&result["usage"]));
        let completed = result["is_error"] != json!(true)
            && result["subtype"].as_str().map_or(true, |s| s == "success");
        let main_loop = match reported {
            Some(tokens) if completed => tokens,
            Some(tokens) => tokens.max(seen),
            None => seen,
        };
        let cache_read = if completed && reported.is_some() {
            tokens(&result["usage"]["cache_read_input_tokens"])
        } else {
            seen_cache
        };
        self.turn.result_observed = true;
        self.turn.main_loop += main_loop;
        self.turn.cache_read += cache_read.min(main_loop);

        let attributable = self.baseline.is_some() || !self.resumed;
        if attributable {
            self.add_result_delta(result);
        }
        self.baseline = Some(json!({
            "modelUsage": result["modelUsage"],
            "total_cost_usd": result["total_cost_usd"],
        }));
        self.resumed = false;
    }

    fn add_result_delta(&mut self, result: &Value) {
        let before = self.baseline.take().unwrap_or(Value::Null);
        // A counter that went down restarted, so its whole value is new.
        let delta = |now: &Value, before: &Value| {
            let (now, before) = (count(now), count(before));
            if now >= before {
                now - before
            } else {
                now
            }
        };
        let (mut all_units, mut main_model) = (0.0, None);
        for (model, usage) in result["modelUsage"].as_object().into_iter().flatten() {
            let previous = &before["modelUsage"][model];
            let part = |key: &str| delta(&usage[key], &previous[key]).round() as u64;
            let (read, created) = (
                part("cacheReadInputTokens"),
                part("cacheCreationInputTokens"),
            );
            let input = part("inputTokens") + read + created;
            let output = part("outputTokens");
            if input + output == 0 {
                continue;
            }
            let units = price_units(
                (input - read - created) as f64,
                read as f64,
                created as f64,
                output as f64,
            );
            all_units += units;
            let main = self.main_model.as_deref();
            if usage["costUSD"].is_number() && main.is_some_and(|main| same_model(main, model)) {
                main_model = Some((units, delta(&usage["costUSD"], &previous["costUSD"])));
            }
            // TypeScript `compactTurnModelUsage`: input includes cache, and a cache counter
            // Claude did not report stays unknown.
            let row = self.turn.models.entry(model).or_insert_with(|| json!({}));
            let mut add = |key: &str, value: u64| {
                row[key] = json!(row[key].as_u64().unwrap_or(0) + value);
            };
            add("inputTokens", input);
            add("outputTokens", output);
            add("totalTokens", input + output);
            if usage["cacheReadInputTokens"].is_number() {
                add("cacheReadInputTokens", read);
            }
            if usage["cacheCreationInputTokens"].is_number() {
                add("cacheCreationInputTokens", created);
            }
        }
        if result["total_cost_usd"]
            .as_f64()
            .is_some_and(f64::is_finite)
        {
            let cost = delta(&result["total_cost_usd"], &before["total_cost_usd"]);
            self.turn.cost = Some(self.turn.cost.unwrap_or(0.0) + cost);
            // Without the model's own cost, the split assumes one price for all models.
            let (units, spent) = main_model.unwrap_or((all_units, cost));
            let usage = |key: &str| count(&result["usage"][key]);
            let main_units = price_units(
                usage("input_tokens"),
                usage("cache_read_input_tokens"),
                usage("cache_creation_input_tokens"),
                usage("output_tokens"),
            );
            if units > 0.0 && main_units > 0.0 {
                let main = (spent * (main_units / units).min(1.0)).min(cost);
                self.turn.main_cost = Some(self.turn.main_cost.unwrap_or(0.0) + main);
            }
        }
    }

    /// The accounting fields of the turn's `turn.completed` payload; starts the next turn.
    pub fn finish_turn(&mut self) -> Value {
        // Requests of a turn that ended without a result still count.
        let (seen, seen_cache) = self.settle_requests();
        let turn = std::mem::take(&mut self.turn);
        let main_loop = turn.main_loop + seen;
        let mut fields = json!({
            "claudeResultObserved": turn.result_observed,
            "tokenAccountingVersion": 1,
            "mainLoopTokens": main_loop,
            "mainLoopCacheReadTokens": (turn.cache_read + seen_cache).min(main_loop),
        });
        if !turn.models.is_empty() {
            fields["modelUsage"] = Value::Object(turn.models);
        }
        if let Some(cost) = turn.cost {
            fields["totalCostUsd"] = json!(cost);
            if let Some(main) = turn.main_cost {
                fields["mainLoopCostUsd"] = json!(main);
            }
        }
        fields
    }
}

// ---------------------------------------------------------------------------
// Control requests
// ---------------------------------------------------------------------------

/// Sends a control request and returns its successful response (`null` when Claude sends no
/// payload). Other output that arrives meanwhile is dropped. `None` on an error or timeout.
pub(super) async fn control_request<W, R>(
    pipe: &mut W,
    lines: &mut Lines<R>,
    request: Value,
    timeout: Duration,
) -> Option<Value>
where
    W: AsyncWrite + Unpin,
    R: AsyncBufRead + Unpin,
{
    control_request_among(pipe, lines, &mut VecDeque::new(), request, timeout).await
}

/// Gives a new process its MCP servers and waits until they are connected. Returns whether this
/// Claude does not know the request; one that answers late still gets the servers.
pub(super) async fn refuses_mcp_servers<W, R>(
    pipe: &mut W,
    lines: &mut Lines<R>,
    skipped: &mut VecDeque<String>,
    servers: Value,
) -> bool
where
    W: AsyncWrite + Unpin,
    R: AsyncBufRead + Unpin,
{
    let request = json!({ "subtype": super::SET_MCP_SERVERS, "servers": servers });
    match control_answer(pipe, lines, skipped, request, CONTROL_TIMEOUT).await {
        Some(Some(answer)) => {
            for (server, error) in answer["errors"].as_object().into_iter().flatten() {
                tracing::warn!(%server, %error, "Claude could not connect an MCP server");
            }
            false
        }
        Some(None) => true,
        None => false,
    }
}

/// Like [`control_request`], but keeps the other output in `skipped`.
pub(super) async fn control_request_among<W, R>(
    pipe: &mut W,
    lines: &mut Lines<R>,
    skipped: &mut VecDeque<String>,
    request: Value,
    timeout: Duration,
) -> Option<Value>
where
    W: AsyncWrite + Unpin,
    R: AsyncBufRead + Unpin,
{
    let answer = control_answer(pipe, lines, skipped, request, timeout).await;
    answer.flatten()
}

/// `Some(None)` is a refusal, `None` no answer.
async fn control_answer<W, R>(
    pipe: &mut W,
    lines: &mut Lines<R>,
    skipped: &mut VecDeque<String>,
    request: Value,
    timeout: Duration,
) -> Option<Option<Value>>
where
    W: AsyncWrite + Unpin,
    R: AsyncBufRead + Unpin,
{
    let exchange = async {
        let request_id = write_control_request(pipe, request).await?;
        loop {
            let line = lines.next_line().await.ok()??;
            let Ok(val) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            if let Some(response) = control_response(&val, &request_id) {
                return Some(response);
            }
            skipped.push_back(line);
        }
    };
    tokio::time::timeout(timeout, exchange).await.ok().flatten()
}

async fn write_control_request<W: AsyncWrite + Unpin>(
    pipe: &mut W,
    request: Value,
) -> Option<String> {
    let request_id = format!("saint-{}", Uuid::new_v4());
    let frame = json!({
        "type": "control_request",
        "request_id": request_id,
        "request": request,
    });
    pipe.write_all(format!("{frame}\n").as_bytes()).await.ok()?;
    pipe.flush().await.ok()?;
    Some(request_id)
}

/// The outcome of `request_id` if `line` answers it: `Some(None)` is a refusal.
fn control_response(line: &Value, request_id: &str) -> Option<Option<Value>> {
    if line["type"] != "control_response" || line["response"]["request_id"] != request_id {
        return None;
    }
    let succeeded = line["response"]["subtype"] == "success";
    Some(succeeded.then(|| line["response"]["response"].clone()))
}

/// Interrupts the running turn and returns the `result` that settles it. Background tasks go on
/// and messages Claude has not read are dropped; a CLI that knows neither option stops the tasks
/// too. `None` when Claude does not settle in time or still has a queued message to answer: the
/// process cannot be reused then. Main-conversation responses that arrive meanwhile still count
/// as usage, and what concerns background tasks goes to `skipped`.
pub(super) async fn interrupt<W, R>(
    pipe: &mut W,
    lines: &mut Lines<R>,
    skipped: &mut VecDeque<String>,
    usage: &mut ClaudeUsage,
    timeout: Duration,
) -> Option<Value>
where
    W: AsyncWrite + Unpin,
    R: AsyncBufRead + Unpin,
{
    let settle = async {
        let request = json!({
            "subtype": "interrupt", "spare_background_tasks": true, "cancel_queued": true,
        });
        let request_id = write_control_request(pipe, request).await?;
        let (mut acknowledged, mut result) = (false, None);
        while !acknowledged || result.is_none() {
            let line = lines.next_line().await.ok()??;
            let Ok(val) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            if let Some(response) = control_response(&val, &request_id) {
                let queued = &response?["still_queued"];
                if queued.as_array().is_some_and(|q| !q.is_empty()) {
                    return None;
                }
                acknowledged = true;
            } else if !val["parent_tool_use_id"].is_null() {
                skipped.push_back(line);
            } else {
                match val["type"].as_str() {
                    Some("assistant") => usage.on_assistant(&val),
                    Some("result") => result = Some(val),
                    Some(
                        "system"
                        | "control_request"
                        | "control_cancel_request"
                        | "control_response"
                        | "command_lifecycle",
                    ) => skipped.push_back(line),
                    _ => {}
                }
            }
        }
        result
    };
    tokio::time::timeout(timeout, settle).await.ok().flatten()
}

// ---------------------------------------------------------------------------
// Processes
// ---------------------------------------------------------------------------

/// The first lines a CLI wrote to stderr. Shared, because a live process has no end of stream.
#[derive(Clone, Default)]
pub(super) struct StderrTail(Arc<Mutex<String>>);

impl StderrTail {
    /// Reads `stream` until it ends; the handle finishes then.
    pub fn collect(
        stream: Option<tokio::process::ChildStderr>,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let tail = Self::default();
        let sink = tail.clone();
        let task = tokio::spawn(async move {
            let Some(stream) = stream else { return };
            let mut lines = BufReader::new(stream).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut buf = sink.0.lock().unwrap_or_else(|e| e.into_inner());
                if buf.len() < STDERR_LIMIT {
                    buf.push_str(&line);
                    buf.push('\n');
                }
            }
        });
        (tail, task)
    }

    pub fn take(&self) -> String {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// What a turn learned about its process and the next turn needs.
pub(super) struct ClaudeSession {
    pub fingerprint: String,
    pub equipment: ClaudeEquipment,
    pub options: ClaudeOptions,
    pub usage: ClaudeUsage,
    pub context_window: Option<f64>,
    /// The fast-mode state last published (TypeScript `lastFastModeSignature`).
    pub fast_mode: Option<Value>,
    /// The background tasks Claude last listed.
    pub background_tasks: Vec<String>,
    /// Saint turned off the compaction Claude prepares by itself.
    pub precompute_off: bool,
    /// The user allowed every command and file change until this process ends.
    pub allow_all: bool,
    pub mcp: Option<FastToolsMcpTurnConfig>,
    pub cwd: Option<PathBuf>,
    /// The conversation it holds, which the next turn must want to continue.
    pub session_id: Option<String>,
    /// The thread's generation when the process started; see [`ClaudeProcesses::retire`].
    pub generation: u64,
}

impl ClaudeSession {
    /// Takes in the full list of what runs in the background, if `line` is one.
    pub fn hear_tasks(&mut self, line: &Value) -> bool {
        let listed = line["type"] == "system" && line["subtype"] == "background_tasks_changed";
        if listed {
            let tasks = line["tasks"].as_array().into_iter().flatten();
            let ids = tasks.map(|task| task["task_id"].as_str().unwrap_or_default().to_string());
            self.background_tasks = ids.collect();
        }
        listed
    }
}

/// Where the lines go that are not Claude's main conversation.
pub(super) struct ClaudeWork<'a> {
    pub subagents: &'a mut NativeSubagentMaterializer,
    pub children: &'a mut ChildConversationStreams,
    pub notices: &'a mut ClaudeNotices,
    pub calls: &'a mut ClaudeCalls,
    pub agents: &'a mut ClaudeAgentIds,
    /// Only while a turn runs that a `saint_batch` can end.
    pub reply: Option<&'a mut super::batch_reply::BatchReply>,
}

/// What a turn leaves to its process, so that background tasks can go on without it.
pub(super) struct Background {
    /// The last turn, which the news belongs to, without its prompt.
    pub turn: LiveTurnRequest,
    pub subagents: NativeSubagentMaterializer,
    pub children: ChildConversationStreams,
    pub notices: ClaudeNotices,
    pub calls: ClaudeCalls,
    pub agents: ClaudeAgentIds,
    pub requests: ClaudeTasks,
    pub monitor_events: MonitorEvents,
    /// Lines Claude wrote that nobody has handled yet.
    pub skipped: VecDeque<String>,
    /// The `init` that announces an answer; Claude's first word after it starts the turn.
    pub opening: Option<String>,
}

/// What a line between two turns asks for.
enum Heard {
    Nothing,
    /// This has to be written to Claude.
    Reply(String),
    /// Claude needs a turn.
    Turn,
}

impl Background {
    fn hear(&mut self, session: &mut ClaudeSession, text: &str) -> Heard {
        let Ok(mut line) = serde_json::from_str::<Value>(text.trim()) else {
            return Heard::Nothing;
        };
        let main = line["parent_tool_use_id"].is_null();
        match line["type"].as_str() {
            Some("assistant" | "stream_event") if main => return Heard::Turn,
            Some("system") if line["subtype"] == "init" => {
                self.opening = Some(text.to_string());
                return Heard::Nothing;
            }
            Some("control_request") => {
                let mut work = ClaudeWork {
                    subagents: &mut self.subagents,
                    children: &mut self.children,
                    notices: &mut self.notices,
                    calls: &mut self.calls,
                    agents: &mut self.agents,
                    reply: None,
                };
                if let Some(answer) = claude_hooks::answer(&self.turn, &mut work, &line) {
                    return Heard::Reply(answer);
                }
                let turn = &self.turn;
                let asker = Asker {
                    state: &turn.state,
                    thread_id: &turn.thread_id,
                    turn_id: &turn.turn_id,
                    runtime_mode: &turn.runtime_mode,
                    saint_tools: crate::provider_requests::SaintTools::of(
                        &turn.state,
                        &turn.thread_id,
                        &turn.turn_id,
                    ),
                };
                let answer = claude_requests::answer_without_turn(asker, session.allow_all, &line);
                return answer.map_or(Heard::Turn, Heard::Reply);
            }
            _ => {}
        }
        let mut work = ClaudeWork {
            subagents: &mut self.subagents,
            children: &mut self.children,
            notices: &mut self.notices,
            calls: &mut self.calls,
            agents: &mut self.agents,
            reply: None,
        };
        if !route_claude_line(&self.turn, &mut work, &mut line) {
            return Heard::Nothing;
        }
        if session.hear_tasks(&line) && session.background_tasks.is_empty() {
            self.settle(true);
        }
        self.requests
            .on_line(&line)
            .map_or(Heard::Nothing, Heard::Reply)
    }

    /// The control request for a command on one task.
    fn command(&mut self, request: TaskRequest) -> Option<String> {
        let call = |id: &str| self.agents.current_call(id).to_string();
        let open = |id: &str| {
            self.calls
                .call(id)
                .or_else(|| self.children.call(id))
                .is_some()
        };
        self.requests.request(request, &self.notices, call, open)
    }

    fn settle(&mut self, finished: bool) {
        let state = &self.turn.state;
        self.children.flush(
            state,
            finished,
            &seal_segment_message,
            &emit_reasoning_activity,
            &emit_activity,
        );
        let status = if finished { "completed" } else { "stopped" };
        self.subagents.settle_all(state, status);
    }

    /// Claude is gone, and its background tasks with it.
    fn abandon(&mut self) {
        for notice in self.notices.abandon() {
            emit_notice(&self.turn, notice);
        }
        self.settle(false);
    }
}

pub(super) struct ClaudeProcess {
    pub child: Child,
    pub tree: ChildTree,
    pub stdin: ChildStdin,
    pub lines: Lines<BufReader<ChildStdout>>,
    pub stderr: StderrTail,
    pub stderr_task: tokio::task::JoinHandle<()>,
    pub session: ClaudeSession,
    /// Set while no turn owns the process.
    pub background: Option<Box<Background>>,
}

impl ClaudeProcess {
    /// Whether the next turn can run in this process.
    pub fn accepts(&self, fingerprint: &str, equipment: &ClaudeEquipment, generation: u64) -> bool {
        let mut needed = equipment.clone();
        // Images are part of the prompt, so a missing folder is no reason to end background tasks.
        needed.attachments &= self.session.background_tasks.is_empty();
        self.session.generation == generation
            && self.session.fingerprint == fingerprint
            && self.session.equipment.covers(&needed)
    }

    /// Applies the turn's options to the live process (TypeScript `sendTurnCore`). Returns
    /// whether the model changed, or `None` if Claude refused or did not answer.
    pub async fn apply_options(&mut self, next: &ClaudeOptions) -> Option<bool> {
        let current = &self.session.options;
        let model_changed = current.model != next.model;
        let mut requests = Vec::new();
        if model_changed {
            let mut request = json!({ "subtype": "set_model" });
            if let Some(model) = &next.model {
                request["model"] = json!(model);
            }
            requests.push(request);
        }
        if let Some(settings) = current.changed_settings(next) {
            requests.push(json!({ "subtype": "apply_flag_settings", "settings": settings }));
        }
        // Sent on every turn: a tool can have changed Claude's mode since.
        requests.push(json!({ "subtype": "set_permission_mode", "mode": next.permission_mode }));
        // What Claude writes meanwhile is about its background tasks.
        let mut unread = VecDeque::new();
        let skipped = match &mut self.background {
            Some(background) => &mut background.skipped,
            None => &mut unread,
        };
        for request in requests {
            let (pipe, lines) = (&mut self.stdin, &mut self.lines);
            control_request_among(pipe, lines, skipped, request, CONTROL_TIMEOUT).await?;
        }
        self.session.options = next.clone();
        if model_changed {
            self.session.context_window = None;
        }
        Some(model_changed)
    }

    /// Lets Claude exit by closing its input, and kills the process tree if it does not.
    pub async fn shutdown(self) {
        let Self {
            mut child,
            tree,
            stdin,
            mut lines,
            session,
            background,
            ..
        } = self;
        if let Some(mut background) = background {
            background.abandon();
        }
        drop(stdin);
        let exit = async {
            // A full pipe would keep it from exiting.
            while let Ok(Some(_)) = lines.next_line().await {}
            let _ = child.wait().await;
        };
        if tokio::time::timeout(EXIT_TIMEOUT, exit).await.is_err() {
            tree.kill();
            let _ = child.kill().await;
        }
        drop(session);
    }
}

/// Failures that keep a process from ever working again (TypeScript
/// `claudeAssistantErrorRequiresProcessRestart`): it caches the account it started with.
pub(super) fn is_account_error(code: &str) -> bool {
    matches!(
        code,
        "authentication_failed"
            | "oauth_org_not_allowed"
            | "account_on_hold"
            | "verification_required"
            | "billing_error"
            | "cloud_credential_error"
    )
}

type Claim = oneshot::Sender<ClaudeProcess>;

/// The idle Claude processes of this server, by thread.
#[derive(Default)]
pub(crate) struct ClaudeProcesses {
    inner: Mutex<Inner>,
    /// Copies of the threads' conversations, compacted for a later turn.
    pub(super) compactions: Compactions,
}

struct IdleEntry {
    id: Uuid,
    /// Dropping it ends the idle task, which stops the process.
    claim: oneshot::Sender<Claim>,
    commands: mpsc::UnboundedSender<TaskRequest>,
    since: Instant,
    cwd: Option<PathBuf>,
    /// Closes when the idle task is done, after the process exited.
    ended: watch::Receiver<()>,
}

impl IdleEntry {
    async fn stop(self) {
        let mut ended = self.ended;
        drop(self.claim);
        let _ = ended.changed().await;
    }
}

#[derive(Default)]
struct Inner {
    idle: HashMap<String, IdleEntry>,
    /// How often each thread's conversation was dropped. A turn that started before the last
    /// drop must not leave its process, or its resume cursor, to the next turn.
    generations: HashMap<String, u64>,
    /// The subagents of each thread's conversation, which later turns can resume.
    agents: HashMap<String, (u64, ClaudeAgentIds)>,
}

impl ClaudeProcesses {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn generation(&self, thread_id: &str) -> u64 {
        self.lock().generations.get(thread_id).copied().unwrap_or(0)
    }

    /// The subagents the thread's conversation launched so far.
    pub fn agents(&self, thread_id: &str) -> ClaudeAgentIds {
        let generation = self.generation(thread_id);
        let inner = self.lock();
        let known = inner.agents.get(thread_id);
        let current = known.filter(|(known, _)| *known == generation);
        current
            .map(|(_, agents)| agents.clone())
            .unwrap_or_default()
    }

    pub fn keep_agents(&self, thread_id: &str, generation: u64, agents: ClaudeAgentIds) {
        let kept = (generation, agents);
        self.lock().agents.insert(thread_id.to_string(), kept);
    }

    /// Keeps a turn that is running now from leaving its process to a later one.
    pub fn invalidate(&self, thread_id: &str) {
        self.compactions.forget(thread_id);
        *self
            .lock()
            .generations
            .entry(thread_id.to_string())
            .or_default() += 1;
    }

    /// Stops the thread's idle process and keeps a running turn from parking its own.
    pub fn retire(&self, thread_id: &str) {
        self.invalidate(thread_id);
        self.stop_idle(thread_id);
    }

    /// Stops the idle processes working in `dir` and waits until they are gone: on Windows a
    /// process keeps its working directory from being deleted.
    pub async fn release_dir(&self, dir: &Path) {
        let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        let inside = |cwd: &Path| {
            std::fs::canonicalize(cwd)
                .as_deref()
                .unwrap_or(cwd)
                .starts_with(&dir)
        };
        self.compactions.stop_where(inside).await;
        let entries: Vec<IdleEntry> = {
            let mut inner = self.lock();
            let threads: Vec<String> = inner
                .idle
                .iter()
                .filter(|(_, entry)| entry.cwd.as_deref().is_some_and(inside))
                .map(|(thread, _)| thread.clone())
                .collect();
            threads
                .iter()
                .filter_map(|thread| inner.idle.remove(thread))
                .collect()
        };
        for entry in entries {
            entry.stop().await;
        }
    }

    /// [`Self::retire`] that returns once the idle process is gone.
    pub async fn retire_and_wait(&self, thread_id: &str) {
        self.compactions.forget_and_wait(thread_id).await;
        self.invalidate(thread_id);
        let entry = self.lock().idle.remove(thread_id);
        if let Some(entry) = entry {
            entry.stop().await;
        }
    }

    /// Stops the thread's idle process; the conversation can still be resumed.
    pub fn stop_idle(&self, thread_id: &str) {
        self.compactions.forget(thread_id);
        self.lock().idle.remove(thread_id);
    }

    /// The threads with an idle process, and how long each has waited.
    pub(crate) fn idle(&self) -> Vec<(String, Duration)> {
        let inner = self.lock();
        let waiting = inner.idle.iter();
        waiting
            .map(|(thread, entry)| (thread.clone(), entry.since.elapsed()))
            .collect()
    }

    /// [`Self::stop_idle`] for a process that has waited this long; whether there was one.
    pub(crate) fn stop_idle_since(&self, thread_id: &str, idle_for: Duration) -> bool {
        let entry = {
            let mut inner = self.lock();
            match inner.idle.get(thread_id) {
                Some(entry) if entry.since.elapsed() >= idle_for => inner.idle.remove(thread_id),
                _ => None,
            }
        };
        if entry.is_none() {
            return false;
        }
        self.compactions.forget(thread_id);
        true
    }

    /// Takes over the thread's idle process, if it is still running.
    pub(super) async fn claim(&self, thread_id: &str) -> Option<ClaudeProcess> {
        let idle = self.lock().idle.remove(thread_id)?;
        let (tx, rx) = oneshot::channel();
        idle.claim.send(tx).ok()?;
        rx.await.ok()
    }

    /// Hands the thread's idle process a command without taking it over. `None` when there is no
    /// such process; the answer is dropped when the process ends first.
    pub(super) fn control(
        &self,
        thread_id: &str,
        command: TaskCommand,
    ) -> Option<oneshot::Receiver<Outcome>> {
        let (reply, answer) = oneshot::channel();
        let inner = self.lock();
        let entry = inner.idle.get(thread_id)?;
        entry.commands.send(TaskRequest { command, reply }).ok()?;
        Some(answer)
    }

    /// Forgets the idle process `id`. False when it is no longer the thread's.
    fn leave(&self, thread_id: &str, id: Uuid) -> bool {
        let mut inner = self.lock();
        let own = inner
            .idle
            .get(thread_id)
            .is_some_and(|entry| entry.id == id);
        if own {
            inner.idle.remove(thread_id);
        }
        own
    }

    #[cfg(test)]
    #[cfg_attr(windows, allow(dead_code))]
    pub fn is_idle(&self, thread_id: &str) -> bool {
        self.lock().idle.contains_key(thread_id)
    }
}

/// Keeps a settled turn's process for the thread's next turn.
pub(super) fn park(state: &Arc<AppState>, thread_id: &str, process: ClaudeProcess) {
    park_for(state, thread_id, process, IDLE_LIMIT);
}

fn park_for(state: &Arc<AppState>, thread_id: &str, process: ClaudeProcess, limit: Duration) {
    if let Some(mcp) = &process.session.mcp {
        mcp.suspend(!process.session.background_tasks.is_empty());
    }
    let id = Uuid::new_v4();
    let (claim, claimed) = oneshot::channel();
    let (commands, asked) = mpsc::unbounded_channel();
    let (running, ended) = watch::channel(());
    {
        let mut inner = state.claude_processes.lock();
        let current = inner.generations.get(thread_id).copied().unwrap_or(0);
        if current != process.session.generation {
            drop(inner);
            tokio::spawn(process.shutdown());
            return;
        }
        let entry = IdleEntry {
            id,
            claim,
            commands,
            since: Instant::now(),
            cwd: process.session.cwd.clone(),
            ended,
        };
        inner.idle.insert(thread_id.to_string(), entry);
    }
    let thread_id = thread_id.to_string();
    let state = state.clone();
    tokio::spawn(async move {
        let idle = IdleProcess {
            state: &state,
            thread_id: &thread_id,
            id,
        };
        let end = idle.wait(process, claimed, asked, limit).await;
        state
            .turn_runtime
            .set_background(&state, &thread_id, false)
            .await;
        let process = match end {
            Idle::Claimed(claim, process) => match claim.send(process) {
                Ok(()) => return,
                // The turn that asked for it is gone.
                Err(process) => process,
            },
            Idle::Turn(turn_id, process) => return start_woken_turn(turn_id, process),
            Idle::Ended(process) => process,
        };
        state.claude_processes.leave(&thread_id, id);
        process.shutdown().await;
        drop(running);
    });
}

enum Idle {
    Claimed(Claim, ClaudeProcess),
    /// Claude needs this turn, which the thread is already taken for.
    Turn(String, ClaudeProcess),
    Ended(ClaudeProcess),
}

struct IdleProcess<'a> {
    state: &'a Arc<AppState>,
    thread_id: &'a str,
    id: Uuid,
}

impl IdleProcess<'_> {
    /// Takes the thread for a turn of the process. `None` while another turn has it.
    fn take_turn(&self) -> Option<String> {
        let turn_id = Uuid::new_v4().to_string();
        let runtime = &self.state.turn_runtime;
        if !runtime.occupy(self.thread_id, &turn_id) {
            return None;
        }
        if self.state.claude_processes.leave(self.thread_id, self.id) {
            return Some(turn_id);
        }
        // Someone takes the process over, or it has to end.
        runtime.release(self.thread_id, &turn_id);
        None
    }

    async fn wait(
        &self,
        mut process: ClaudeProcess,
        mut claimed: oneshot::Receiver<Claim>,
        mut asked: mpsc::UnboundedReceiver<TaskRequest>,
        limit: Duration,
    ) -> Idle {
        let Some(mut background) = process.background.take() else {
            return Idle::Ended(process);
        };
        let mut works = false;
        let mut wants_turn = false;
        let mut deadline = tokio::time::Instant::now() + limit;
        // The background goes wherever the process goes.
        macro_rules! end {
            ($end:expr) => {{
                process.background = Some(background);
                return $end(process);
            }};
        }
        loop {
            let tasks = !process.session.background_tasks.is_empty();
            if works != tasks {
                works = tasks;
                if let Some(mcp) = process.session.mcp.as_ref().filter(|_| !works) {
                    mcp.suspend(false);
                }
                deadline = tokio::time::Instant::now() + limit;
                let runtime = &self.state.turn_runtime;
                runtime
                    .set_background(self.state, self.thread_id, works)
                    .await;
            }
            let reply = tokio::select! {
                biased;
                claim = &mut claimed => match claim {
                    Ok(claim) => end!(|process| Idle::Claimed(claim, process)),
                    Err(_) => end!(Idle::Ended),
                },
                () = tokio::time::sleep_until(deadline), if !works => end!(Idle::Ended),
                Some(request) = asked.recv() => background.command(request),
                () = tokio::time::sleep(TURN_RETRY), if wants_turn => {
                    if let Some(turn_id) = self.take_turn() {
                        end!(|process| Idle::Turn(turn_id, process));
                    }
                    None
                }
                line = async {
                    match background.skipped.pop_front() {
                        Some(line) => Ok(Some(line)),
                        None => process.lines.next_line().await,
                    }
                }, if !wants_turn => {
                    let Ok(Some(line)) = line else {
                        end!(Idle::Ended);
                    };
                    match background.hear(&mut process.session, &line) {
                        Heard::Nothing => None,
                        Heard::Reply(reply) => Some(reply),
                        Heard::Turn => {
                            background.skipped.push_front(line);
                            if let Some(opening) = background.opening.take() {
                                background.skipped.push_front(opening);
                            }
                            wants_turn = true;
                            if let Some(turn_id) = self.take_turn() {
                                end!(|process| Idle::Turn(turn_id, process));
                            }
                            None
                        }
                    }
                }
            };
            if let Some(reply) = reply {
                if write_claude_line(&mut process.stdin, &reply).await.is_err() {
                    end!(Idle::Ended);
                }
            }
        }
    }
}

#[cfg(all(test, unix))]
#[path = "claude_live_tests.rs"]
pub(crate) mod tests;
