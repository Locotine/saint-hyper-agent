//! One turn of Antigravity, which speaks the Agent Client Protocol over stdio (TypeScript
//! `AcpSessionRuntime.ts` and `AntigravityAcpAdapter.ts`).
//!
//! The steps run in order: initialize, sign in when needed, open the session, choose the model
//! and the mode, send the prompt. Whatever the agent sends while a step waits for its answer,
//! updates as well as its own requests, is handled by that wait.

mod launch;
mod options;
mod questions;
#[cfg(all(test, unix))]
mod tests;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use base64::Engine;
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines},
    process::{ChildStdin, ChildStdout},
    sync::oneshot,
    task::JoinSet,
    time::Instant,
};
use uuid::Uuid;

use super::{
    claude_requests::Answer, emit_activity, emit_reasoning_activity, emit_tasks, emit_tool_row,
    seal_segment_message,
};
use crate::{
    provider_requests as requests,
    provider_runtime::{settle_response, AssistantSegment, ReasoningTracker},
    AppState,
};
use launch::Env;
use options::Modes;

const INITIALIZE_LIMIT: Duration = Duration::from_secs(20);
const SIGN_IN_LIMIT: Duration = Duration::from_secs(30);
const SESSION_LIMIT: Duration = Duration::from_secs(20);
const SETTING_LIMIT: Duration = Duration::from_secs(30);
/// A subagent works in one tool call without a word.
const SUBAGENT_IDLE: Duration = Duration::from_secs(60 * 60);
/// How long a stopped agent gets to save its session.
const LEAVE_LIMIT: Duration = Duration::from_millis(2_500);
const METHOD_NOT_FOUND: i64 = -32601;
const PROVIDER: &str = "antigravity";
const NAME: &str = "Antigravity";

/// Commands Saint answers itself in an Antigravity thread (`@saint/shared`
/// `ANTIGRAVITY_SAINT_HANDLED_SLASH_COMMANDS`): over ACP the model would get them as plain text.
const SAINT_COMMANDS: [&str; 8] = [
    "usage", "quota", "credits", "context", "mcp", "model", "config", "help",
];

/// Why a turn that is one of Saint's own commands is not sent (TypeScript
/// `antigravitySlashGuard.ts`). In print mode the CLI answers all but `/credits` itself.
fn refused_command(prompt: &str, print_mode: bool) -> Option<String> {
    let line = prompt.trim().strip_prefix('/')?;
    let command = line.split(char::is_whitespace).next()?.to_lowercase();
    let refused =
        SAINT_COMMANDS.contains(&command.as_str()) && !(print_mode && command != "credits");
    refused.then(|| format!("Saint handles /{command} in the app; it is not sent to Antigravity's model. Run it from Saint's composer."))
}

fn text(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

pub(crate) type EmitDelta<'a> =
    dyn Fn(&AppState, &str, &str, &str, &str, &str, &str) + Send + Sync + 'a;

pub(crate) struct AcpTurn<'a> {
    pub state: &'a Arc<AppState>,
    pub binary: &'a Path,
    /// The provider instance's `config`.
    pub config: &'a Value,
    pub thread_id: &'a str,
    pub turn_id: &'a str,
    pub cwd: Option<&'a str>,
    pub additional_directories: &'a [String],
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub runtime_mode: &'a str,
    pub plan_mode: bool,
    pub resume_id: Option<&'a str>,
    /// What Saint says before the user's prompt.
    pub preamble: &'a str,
    pub prompt: &'a str,
    pub images: &'a [(PathBuf, String)],
    /// Files of any kind came with the prompt.
    pub has_attachments: bool,
    /// URL and token of Saint's MCP server.
    pub gateway: Option<(&'a str, &'a str)>,
    pub connectors: &'a [(String, String)],
}

/// Where the turn's answer goes.
pub(crate) struct Output<'a> {
    pub text: &'a mut String,
    pub resume_id: &'a mut Option<String>,
    pub reasoning: &'a mut ReasoningTracker,
    pub segment: &'a mut AssistantSegment,
    pub emit_delta: &'a EmitDelta<'a>,
}

pub(crate) enum Outcome {
    Completed,
    Interrupted,
    /// The CLI does not speak the protocol.
    Unavailable(String),
    Failed(String),
}

/// Why a step did not get its answer.
enum Stop {
    Interrupted,
    /// The agent's output ended.
    Closed,
    TimedOut(Duration),
    Refused {
        code: i64,
        message: String,
    },
    Broken(String),
}

#[derive(Clone, Copy)]
enum Limit {
    Total(Duration),
    /// Time without any sign of work.
    Idle(Duration),
}

enum Kind {
    Approval(&'static str),
    Question,
}

/// A request of the agent that waits for the user.
struct Open {
    rpc_id: Value,
    request_id: String,
    params: Value,
    kind: Kind,
}

struct Client<'a> {
    turn: &'a AcpTurn<'a>,
    out: Output<'a>,
    cancel: &'a mut oneshot::Receiver<()>,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    next_id: u64,
    session: String,
    config: Vec<Value>,
    modes: Value,
    models: Vec<(String, String)>,
    calls: crate::tool_rows::AcpCalls,
    /// The session's past is being replayed, which the thread already has.
    replaying: bool,
    /// The turn is over; the agent only has to stop.
    leaving: bool,
    allow_saint_tools: bool,
    plan_taken: bool,
    failed_tool: Option<String>,
    /// All a planning turn said, across its messages.
    plan_text: String,
    usage: Option<Value>,
    open: HashMap<String, Open>,
    waiting: JoinSet<(String, Option<Answer>)>,
}

fn permission_outcome(decision: &str, options: &Value) -> Value {
    let kinds: &[&str] = match decision {
        "once" => &["allow_once"],
        "acceptForSession" => &["allow_always", "allow_once"],
        "accept" => &["allow_once", "allow_always"],
        "decline" => &["reject_once", "reject_always"],
        _ => &[],
    };
    let options = options.as_array().into_iter().flatten();
    let chosen = kinds.iter().find_map(|kind| {
        let mut options = options.clone();
        options.find_map(|option| text(&option["optionId"]).filter(|_| option["kind"] == *kind))
    });
    match chosen {
        Some(id) => json!({ "outcome": "selected", "optionId": id }),
        None => json!({ "outcome": "cancelled" }),
    }
}

/// The plan Antigravity writes to a file.
fn written_plan(call: &Value) -> Option<&str> {
    let input = &call["rawInput"];
    let locations = call["locations"].as_array().into_iter().flatten();
    let path = text(&input["Path"])
        .or_else(|| locations.into_iter().find_map(|place| text(&place["path"])))?
        .to_lowercase();
    let start = path.strip_suffix("plan.md")?;
    if !(start.is_empty() || start.ends_with(['/', '\\', '_', '-'])) {
        return None;
    }
    let content = call["content"].as_array().into_iter().flatten();
    text(&input["Content"]).or_else(|| {
        content
            .filter(|entry| entry["type"] == "diff")
            .find_map(|entry| text(&entry["newText"]))
    })
}

impl Client<'_> {
    async fn send(&mut self, message: Value) -> Result<(), String> {
        let written = async {
            self.stdin
                .write_all(format!("{message}\n").as_bytes())
                .await?;
            self.stdin.flush().await
        };
        written
            .await
            .map_err(|error| format!("ACP write error: {error}"))
    }

    async fn reply(&mut self, rpc_id: Value, result: Value) -> Result<(), String> {
        self.send(json!({ "jsonrpc": "2.0", "id": rpc_id, "result": result }))
            .await
    }

    /// Sends a request and handles what the agent sends until its answer.
    async fn call(&mut self, method: &str, params: Value, limit: Limit) -> Result<Value, Stop> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await
            .map_err(Stop::Broken)?;
        let (Limit::Total(wait) | Limit::Idle(wait)) = limit;
        let mut deadline = Instant::now() + wait;
        loop {
            // The user may take any time to answer.
            let paused = !self.open.is_empty();
            let message = tokio::select! {
                // Cancelling also answers the open requests, so it has to be seen first.
                biased;
                _ = &mut *self.cancel, if !self.leaving => return Err(Stop::Interrupted),
                Some(answered) = self.waiting.join_next() => {
                    if let Ok((key, answer)) = answered {
                        self.answered(&key, answer).await?;
                    }
                    deadline = Instant::now() + wait;
                    continue;
                }
                line = self.lines.next_line() => match line {
                    Ok(Some(line)) => serde_json::from_str::<Value>(line.trim()),
                    Ok(None) | Err(_) => return Err(Stop::Closed),
                },
                _ = tokio::time::sleep_until(deadline), if !paused => {
                    return Err(Stop::TimedOut(wait));
                }
            };
            let Ok(message) = message else { continue };
            let Some(asked) = message["method"].as_str() else {
                if message["id"] != id {
                    continue;
                }
                let error = &message["error"];
                if error.is_null() {
                    return Ok(message["result"].clone());
                }
                return Err(Stop::Refused {
                    code: error["code"].as_i64().unwrap_or_default(),
                    message: text(&error["message"]).unwrap_or("ACP error").to_string(),
                });
            };
            let works = asked != "session/update"
                || message["params"]["update"]["sessionUpdate"] != "usage_update";
            match message.get("id") {
                Some(rpc_id) if !rpc_id.is_null() => {
                    self.request(rpc_id.clone(), asked, &message["params"])
                        .await?;
                }
                _ => self.notification(asked, &message["params"]),
            }
            if let (Limit::Idle(idle), true) = (limit, works) {
                let idle = if self.calls.runs_subagent() {
                    idle.max(SUBAGENT_IDLE)
                } else {
                    idle
                };
                deadline = Instant::now() + idle;
            }
        }
    }

    fn emit(&self, tone: &str, kind: &str, summary: &str, payload: Value) {
        let AcpTurn {
            state,
            thread_id,
            turn_id,
            ..
        } = self.turn;
        emit_activity(state, thread_id, turn_id, tone, kind, summary, payload);
    }

    fn propose(&mut self, plan: &str) {
        self.plan_taken = true;
        let turn = self.turn;
        crate::proposed_plans::propose(turn.state, turn.thread_id, turn.turn_id, plan);
    }

    fn show_tasks(&self, tasks: Option<Value>) {
        if let (Some(tasks), false) = (tasks, self.leaving) {
            let turn = self.turn;
            emit_tasks(turn.state, turn.thread_id, turn.turn_id, tasks);
        }
    }

    // -----------------------------------------------------------------------
    // What the agent asks
    // -----------------------------------------------------------------------

    async fn request(&mut self, rpc_id: Value, method: &str, params: &Value) -> Result<(), Stop> {
        match method {
            "session/request_permission" => self.permission(rpc_id, params).await,
            "elicitation/create" | "session/elicitation" => self.ask(rpc_id, params).await,
            _ => {
                let message = format!("Method not found: {method}");
                let error = json!({ "code": METHOD_NOT_FOUND, "message": message });
                self.send(json!({ "jsonrpc": "2.0", "id": rpc_id, "error": error }))
                    .await
                    .map_err(Stop::Broken)
            }
        }
    }

    async fn permission(&mut self, rpc_id: Value, params: &Value) -> Result<(), Stop> {
        let turn = self.turn;
        let decided = if self.leaving {
            Some("cancel")
        } else if turn.plan_mode {
            Some("decline")
        } else if self.allow_saint_tools && requests::is_acp_saint_tool(params) {
            Some("once")
        } else {
            (turn.runtime_mode == "full-access").then_some("accept")
        };
        let options = &params["options"];
        if let Some(decision) = decided {
            let outcome = permission_outcome(decision, options);
            if decision != "once" || outcome["outcome"] == "selected" {
                return self
                    .reply(rpc_id, json!({ "outcome": outcome }))
                    .await
                    .map_err(Stop::Broken);
            }
        }
        let request_id = format!("apr-{}", Uuid::new_v4());
        let request_type = requests::acp_request_type(params["toolCall"]["kind"].as_str());
        let runtime = &turn.state.turn_runtime;
        let answer = runtime
            .register_pending_approval(
                turn.state,
                turn.thread_id,
                turn.turn_id,
                &request_id,
                request_type,
            )
            .await
            .ok_or(Stop::Interrupted)?;
        let key = rpc_id.to_string();
        let waited = key.clone();
        self.waiting
            .spawn(async move { (waited, answer.await.ok().map(Answer::Decision)) });
        let detail = requests::acp_request_detail(params);
        self.emit(
            "approval",
            "approval.requested",
            requests::approval_summary(request_type),
            requests::approval_requested(&request_id, request_type, Some(&detail), params),
        );
        let open = Open {
            rpc_id,
            request_id,
            params: params.clone(),
            kind: Kind::Approval(request_type),
        };
        self.open.insert(key, open);
        Ok(())
    }

    async fn ask(&mut self, rpc_id: Value, params: &Value) -> Result<(), Stop> {
        let Some(questions) = questions::form(params).filter(|_| !self.leaving) else {
            return self
                .reply(rpc_id, questions::declined())
                .await
                .map_err(Stop::Broken);
        };
        let turn = self.turn;
        let request_id = Uuid::new_v4().to_string();
        let runtime = &turn.state.turn_runtime;
        let answer = runtime
            .register_pending_user_input(turn.state, turn.thread_id, turn.turn_id, &request_id)
            .await
            .ok_or(Stop::Interrupted)?;
        let key = rpc_id.to_string();
        let waited = key.clone();
        self.waiting
            .spawn(async move { (waited, answer.await.ok().map(Answer::Answers)) });
        let payload = json!({ "requestId": request_id, "questions": questions });
        self.emit(
            "info",
            "user-input.requested",
            "User input requested",
            payload,
        );
        let open = Open {
            rpc_id,
            request_id,
            params: params.clone(),
            kind: Kind::Question,
        };
        self.open.insert(key, open);
        Ok(())
    }

    /// Passes the user's answer on and records that the agent has it.
    async fn answered(&mut self, key: &str, answer: Option<Answer>) -> Result<(), Stop> {
        let Some(open) = self.open.remove(key) else {
            return Ok(());
        };
        let (kind, result, row) = match (&open.kind, answer) {
            (Kind::Approval(request_type), answer) => {
                let decision = match answer {
                    Some(Answer::Decision(decision)) => decision,
                    _ => "cancel".to_string(),
                };
                let outcome = permission_outcome(&decision, &open.params["options"]);
                let payload =
                    requests::approval_resolved(&open.request_id, request_type, &decision);
                let row = (
                    "approval",
                    "approval.resolved",
                    "Approval resolved",
                    payload,
                );
                ("approval", json!({ "outcome": outcome }), row)
            }
            (Kind::Question, answer) => {
                let answers = match answer {
                    Some(Answer::Answers(answers)) => answers,
                    _ => json!({}),
                };
                let given = answers
                    .as_object()
                    .is_some_and(|answers| !answers.is_empty());
                let result = if given {
                    questions::form_reply(&open.params, &answers)
                } else {
                    questions::declined()
                };
                let payload = requests::user_input_resolved(&open.request_id, &answers);
                let summary = "User input submitted";
                let row = ("info", "user-input.resolved", summary, payload);
                ("userInput", result, row)
            }
        };
        let sent = self.reply(open.rpc_id, result).await;
        let turn = self.turn;
        let request = Some(open.request_id.as_str());
        settle_response(
            turn.state,
            turn.thread_id,
            turn.turn_id,
            kind,
            request,
            sent,
        )
        .map_err(Stop::Broken)?;
        let (tone, activity, summary, payload) = row;
        self.emit(tone, activity, summary, payload);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // What the agent reports
    // -----------------------------------------------------------------------

    fn notification(&mut self, method: &str, params: &Value) {
        if method == "session/update" {
            self.update(&params["update"]);
        }
    }

    fn update(&mut self, update: &Value) {
        let turn = self.turn;
        let (state, thread_id, turn_id) = (turn.state, turn.thread_id, turn.turn_id);
        let kind = update["sessionUpdate"].as_str().unwrap_or_default();
        // The state of the session counts whenever it comes.
        match kind {
            "usage_update" => {
                self.usage = crate::token_usage::acp_usage_snapshot(update);
                return self.show_usage();
            }
            "config_option_update" => return self.keep_config(update),
            "current_mode_update" => {
                self.modes["currentModeId"] = update["currentModeId"].clone();
                return;
            }
            _ if self.replaying || self.leaving => return,
            _ => {}
        }
        let work = matches!(
            kind,
            "agent_message_chunk" | "tool_call" | "tool_call_update" | "plan"
        );
        if work {
            if let Some(row) = self.out.reasoning.settle("completed") {
                emit_reasoning_activity(state, thread_id, turn_id, &row);
            }
        }
        let now = || chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let said = update["content"]["text"].as_str().unwrap_or_default();
        match kind {
            "agent_message_chunk" if !said.is_empty() => {
                let out = &mut self.out;
                if let Some(sealed) = out.segment.before_text(out.text, &now()) {
                    seal_segment_message(state, thread_id, turn_id, &sealed);
                }
                out.text.push_str(said);
                if turn.plan_mode {
                    self.plan_text.push_str(said);
                }
                (out.emit_delta)(
                    state,
                    thread_id,
                    turn_id,
                    &out.segment.msg_id,
                    &out.segment.created_at,
                    said,
                    out.text,
                );
            }
            "agent_thought_chunk" => {
                self.out.segment.mark_break();
                let at = std::time::Instant::now();
                if let Some(row) = self.out.reasoning.push(said, &now(), at) {
                    emit_reasoning_activity(state, thread_id, turn_id, &row);
                }
            }
            "tool_call" | "tool_call_update" => self.tool_call(update),
            "plan" => self.show_tasks(crate::task_lists::from_acp_plan(update)),
            _ => {}
        }
    }

    fn tool_call(&mut self, update: &Value) {
        self.out.segment.mark_break();
        let turn = self.turn;
        let id = update["toolCallId"].as_str().unwrap_or_default();
        let title = update["title"].as_str().unwrap_or_default();
        if title.to_lowercase().contains("update_steps") {
            self.show_tasks(crate::task_lists::from_acp_todos(
                &update["rawInput"]["steps"],
            ));
        }
        if let (true, Some(plan)) = (turn.plan_mode, written_plan(update)) {
            self.propose(plan);
        }
        let row = self.calls.on_update(update, std::time::Instant::now());
        self.failed_tool = self.calls.failure(id).or(self.failed_tool.take());
        if let Some(row) = row {
            emit_tool_row(turn.state, turn.thread_id, turn.turn_id, row);
        }
    }

    fn show_usage(&self) {
        let session = Some(self.session.as_str()).filter(|id| !id.is_empty());
        let payload = self
            .usage
            .clone()
            .and_then(|usage| crate::token_usage::context_window_payload(usage, PROVIDER, session));
        if let Some(payload) = payload {
            let summary = "Context usage updated";
            self.emit("info", "context-window.updated", summary, payload);
        }
    }

    // -----------------------------------------------------------------------
    // The session's settings
    // -----------------------------------------------------------------------

    fn keep_config(&mut self, result: &Value) {
        if let Some(options) = result["configOptions"].as_array() {
            self.config.clone_from(options);
        }
    }

    /// Sets an option, unless it already has the value. A value the session does not offer is
    /// refused here, where the message can name those it does.
    async fn set(&mut self, id: &str, value: Value) -> Result<(), Stop> {
        let option = self.config.iter().find(|option| option["id"] == id);
        if let Some(option) = option {
            if option["currentValue"] == value {
                return Ok(());
            }
            let offered: Vec<String> = options::choices(option)
                .into_iter()
                .map(|(value, _)| value)
                .collect();
            let known = |value: &str| offered.iter().any(|offer| offer == value);
            if option["type"] == "select" && !value.as_str().is_some_and(known) {
                return Err(Stop::Broken(format!(
                    "{NAME} does not offer {value} for \"{id}\": expected one of {}.",
                    offered.join(", ")
                )));
            }
        }
        let mut params = json!({ "sessionId": self.session, "configId": id, "value": value });
        if value.is_boolean() {
            params["type"] = json!("boolean");
        }
        let limit = Limit::Total(SETTING_LIMIT);
        let result = self
            .call("session/set_config_option", params, limit)
            .await?;
        self.keep_config(&result);
        Ok(())
    }

    async fn choose_model(&mut self) -> Result<(), Stop> {
        let turn = self.turn;
        let chosen = |value: Option<&'_ str>| {
            let value = value.map(str::trim).filter(|value| !value.is_empty());
            value
                .filter(|value| *value != "default")
                .map(str::to_string)
        };
        let model = chosen(turn.model);
        let effort = chosen(turn.effort)
            .filter(|effort| effort != "auto")
            .map(|effort| effort.to_lowercase());
        let model = model.filter(|model| model != "auto");
        let Some(model) = model else { return Ok(()) };
        // The effort may be part of the name, and then it is the one that was picked.
        let effort = options::label(&model).1.or(effort);
        let option = options::select(&self.config, "model", "model");
        let id = option.and_then(|option| option["id"].as_str().map(str::to_string));
        let offered = option.map(options::choices).unwrap_or_default();
        let find =
            |list: &[(String, String)]| options::antigravity_model(list, &model, effort.as_deref());
        let limit = Limit::Total(SETTING_LIMIT);
        if let (Some(id), Some(value)) = (id, find(&offered)) {
            self.set(&id, json!(value)).await?;
        } else if let Some(value) = find(&self.models) {
            // This list has one entry per effort, so there is no level left to set.
            let params = json!({ "sessionId": self.session, "modelId": value });
            return self
                .call("session/set_model", params, limit)
                .await
                .map(|_| ());
        } else {
            let all = offered.iter().chain(&self.models);
            let names: Vec<&str> = all.map(|(_, name)| name.as_str()).collect();
            if names.is_empty() {
                return Ok(());
            }
            return Err(Stop::Broken(format!(
                "Antigravity does not offer the model \"{model}\". Available models: {}.",
                names.join(", ")
            )));
        }
        let Some(level) = options::select(&self.config, "thought_level", "thought_level") else {
            return Ok(());
        };
        let id = level["id"].as_str().unwrap_or("thought_level").to_string();
        let levels = options::choices(level);
        let has = |wanted: &str| levels.iter().any(|(value, _)| value == wanted);
        let gemini = model.to_lowercase().starts_with("gemini");
        let wanted = effort.or(gemini.then(|| "medium".into()));
        let wanted = match wanted.as_deref() {
            Some(wanted) if has(wanted) => wanted,
            Some("xhigh") if has("high") => "high",
            _ => return Ok(()),
        };
        self.set(&id, json!(wanted)).await
    }

    async fn choose_mode(&mut self) -> Result<(), Stop> {
        let turn = self.turn;
        let modes = Modes::read(&self.modes, &self.config);
        let wanted = modes
            .wanted(turn.runtime_mode, turn.plan_mode)
            .map_err(Stop::Broken)?;
        let Some(mode) = wanted.filter(|mode| modes.current.as_ref() != Some(mode)) else {
            return Ok(());
        };
        let config = options::select(&self.config, "mode", "mode").filter(|option| {
            let choices = options::choices(option);
            choices.iter().any(|(value, _)| *value == mode)
        });
        if let Some(id) = config.and_then(|option| option["id"].as_str()) {
            let id = id.to_string();
            return self.set(&id, json!(mode)).await;
        }
        let params = json!({ "sessionId": self.session, "modeId": mode });
        self.call("session/set_mode", params, Limit::Total(SETTING_LIMIT))
            .await
            .map(|_| ())
    }

    // -----------------------------------------------------------------------
    // The steps of a turn
    // -----------------------------------------------------------------------

    async fn sign_in(&mut self, agent: &Value, env: &Env) -> Result<(), Stop> {
        let request = launch::sign_in(agent, env).map_err(Stop::Broken)?;
        self.call("authenticate", request, Limit::Total(SIGN_IN_LIMIT))
            .await
            .map(|_| ())
    }

    async fn open_session(&mut self, agent: &Value, cwd: &str) -> Result<(), Stop> {
        let turn = self.turn;
        let able = &agent["agentCapabilities"];
        let mut params = json!({ "cwd": cwd, "mcpServers": [] });
        if let Some((url, token)) = turn.gateway {
            let http = able["mcpCapabilities"]["http"] == true;
            params["mcpServers"] = crate::gateway_stdio_proxy::acp_saint_mcp_servers(
                url,
                token,
                turn.connectors,
                http,
            );
        }
        if !turn.additional_directories.is_empty() {
            if able["sessionCapabilities"]["additionalDirectories"].is_null() {
                return Err(Stop::Broken(format!(
                    "This version of {NAME} does not support projects with several folders."
                )));
            }
            params["additionalDirectories"] = json!(turn.additional_directories);
        }
        let limit = Limit::Total(SESSION_LIMIT);
        let result = if let Some(session) = turn.resume_id {
            params["sessionId"] = json!(session);
            let method = if !able["sessionCapabilities"]["resume"].is_null() {
                "session/resume"
            } else if able["loadSession"] == true {
                "session/load"
            } else {
                return Err(Stop::Broken("ACP agent cannot reopen the requested session because it advertises neither session/resume nor session/load.".into()));
            };
            self.replaying = true;
            let result = self.call(method, params, limit).await;
            self.replaying = false;
            result?
        } else {
            self.call("session/new", params, limit).await?
        };
        let session = text(&result["sessionId"]).or(turn.resume_id);
        let Some(session) = session else {
            return Err(Stop::Broken("ACP session returned empty sessionId".into()));
        };
        self.session = session.to_string();
        *self.out.resume_id = Some(session.to_string());
        self.keep_config(&result);
        self.modes = json!({
            "availableModes": result["modes"]["availableModes"],
            "currentModeId": result["modes"]["currentModeId"],
        });
        let models = result["models"]["availableModels"].as_array();
        self.models = models
            .into_iter()
            .flatten()
            .filter_map(|model| {
                let id = text(&model["modelId"])?;
                Some((id.to_string(), text(&model["name"]).unwrap_or(id).into()))
            })
            .collect();
        Ok(())
    }

    fn prompt(&self) -> Result<Value, Stop> {
        let turn = self.turn;
        let mut blocks = Vec::new();
        for (path, mime) in turn.images {
            let bytes = std::fs::read(path).map_err(|error| {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                Stop::Broken(format!("Failed to read the attached image {name}: {error}"))
            })?;
            let data = base64::engine::general_purpose::STANDARD.encode(bytes);
            blocks.push(json!({ "type": "image", "mimeType": mime, "data": data }));
        }
        let mut prompt = turn.prompt.to_string();
        if prompt.trim().is_empty() && !turn.images.is_empty() {
            prompt = "Please inspect the attached image(s).".into();
        }
        if turn.plan_mode {
            prompt = options::plan_prompt(&prompt);
        }
        let prompt = format!("{}{prompt}", turn.preamble);
        if !prompt.is_empty() {
            blocks.push(json!({ "type": "text", "text": prompt }));
        }
        Ok(json!({ "sessionId": self.session, "prompt": blocks }))
    }

    /// Everything before the prompt.
    async fn prepare(&mut self, agent: &Value, env: &Env, cwd: &str) -> Result<(), Stop> {
        let mut opened = self.open_session(agent, cwd).await;
        if let Err(Stop::Refused { code, message }) = &opened {
            if launch::wants_sign_in(*code, message) {
                self.sign_in(agent, env).await?;
                opened = self.open_session(agent, cwd).await;
            }
        }
        if let (Err(Stop::Refused { message, .. }), Some(_)) = (&opened, self.turn.resume_id) {
            return Err(Stop::Broken(format!("{NAME} could not resume the requested native session. Saint refused the fresh fallback to avoid silently losing conversation context. ({message})")));
        }
        opened?;
        self.choose_model().await?;
        self.choose_mode().await
    }

    async fn work(&mut self, idle: Duration) -> Result<Outcome, Stop> {
        let prompt = self.prompt()?;
        let result = self
            .call("session/prompt", prompt, Limit::Idle(idle))
            .await?;
        if self.turn.plan_mode && !self.plan_taken {
            let plan = std::mem::take(&mut self.plan_text);
            self.propose(&plan);
        }
        if result["stopReason"] == "cancelled" && !self.plan_taken {
            // Nobody asked for it: the agent gave up, over a tool if one failed.
            return Ok(match self.failed_tool.take() {
                Some(detail) => Outcome::Failed(detail),
                None => Outcome::Interrupted,
            });
        }
        Ok(Outcome::Completed)
    }

    /// Asks the agent to stop its prompt and lets it save the session.
    async fn leave(&mut self, prompt: u64) {
        self.leaving = true;
        let session = self.session.clone();
        let cancel = json!({ "jsonrpc": "2.0", "method": "session/cancel", "params": { "sessionId": session } });
        let stopped = async {
            self.send(cancel).await.map_err(Stop::Broken)?;
            for (_, open) in std::mem::take(&mut self.open) {
                let result = match &open.kind {
                    Kind::Approval(_) => json!({ "outcome": { "outcome": "cancelled" } }),
                    Kind::Question => questions::declined(),
                };
                self.reply(open.rpc_id, result)
                    .await
                    .map_err(Stop::Broken)?;
            }
            while let Ok(Some(line)) = self.lines.next_line().await {
                let message: Value = serde_json::from_str(line.trim()).unwrap_or_default();
                match (message["method"].as_str(), message.get("id")) {
                    (None, Some(id)) if *id == prompt => break,
                    (Some(method), Some(id)) if !id.is_null() => {
                        self.request(id.clone(), method, &message["params"]).await?;
                    }
                    (Some(method), _) => self.notification(method, &message["params"]),
                    _ => {}
                }
            }
            Ok::<_, Stop>(())
        };
        let _ = tokio::time::timeout(LEAVE_LIMIT, stopped).await;
    }
}

/// How long a prompt may go without a sign of work.
fn idle_limit(env: &Env) -> Duration {
    let set = env
        .first(&["SAINT_ANTIGRAVITY_TURN_IDLE_TIMEOUT_MS"])
        .and_then(|value| value.parse().ok());
    Duration::from_millis(set.filter(|ms| *ms > 0).unwrap_or(600_000))
}

pub(crate) async fn run_turn(
    turn: &AcpTurn<'_>,
    cancel: &mut oneshot::Receiver<()>,
    out: Output<'_>,
) -> Outcome {
    let configured = turn.config["environment"].as_object();
    let env = Env(configured
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_string())))
        .filter(|(_, value)| !value.is_empty())
        .collect());
    let print_mode = env
        .first(&["SAINT_ANTIGRAVITY_TRANSPORT"])
        .is_some_and(|transport| transport.eq_ignore_ascii_case("print"));
    if let Some(refusal) =
        refused_command(turn.prompt, print_mode).filter(|_| !turn.has_attachments)
    {
        return Outcome::Failed(refusal);
    }
    if print_mode {
        return Outcome::Unavailable(format!(
            "{NAME} runs in print mode (SAINT_ANTIGRAVITY_TRANSPORT), which can neither plan nor ask for approval."
        ));
    }
    let cwd = turn
        .cwd
        .filter(|cwd| Path::new(cwd).is_dir())
        .unwrap_or(".");
    let mut command = crate::provider_runtime::build_spawn_command(turn.binary);
    command
        .arg("acp")
        .envs(turn.state.gitlab_auth.child_env_for_scope(None).await)
        .envs(env.0.iter().map(|(key, value)| (key, value)))
        .envs(launch::OWN_ENV)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Stop the whole tree (npm shim -> node) with the child, not just the shim.
    let (mut child, _tree) = match saint_providers::process_tree::spawn(&mut command) {
        Ok(spawned) => spawned,
        Err(error) => {
            return Outcome::Unavailable(format!("Failed to start {NAME} over ACP: {error}"));
        }
    };
    let (Some(stdin), Some(stdout), Some(mut stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Outcome::Unavailable("ACP stdio unavailable".into());
    };
    let errors = tokio::spawn(async move {
        let mut said = Vec::new();
        let _ = stderr.read_to_end(&mut said).await;
        String::from_utf8_lossy(&said).trim().to_string()
    });
    // The gateway authorizes the calls of an active group's coordinator itself.
    let db = turn.state.db.as_ref().and_then(|db| db.lock().ok());
    let coordinates = db.is_some_and(|db| {
        db.is_active_project_agent_coordinator(turn.thread_id)
            .unwrap_or(false)
    });
    let mut client = Client {
        turn,
        out,
        cancel,
        stdin,
        lines: BufReader::new(stdout).lines(),
        next_id: 1,
        session: String::new(),
        config: Vec::new(),
        modes: json!({}),
        models: Vec::new(),
        calls: Default::default(),
        replaying: false,
        leaving: false,
        allow_saint_tools: coordinates && turn.gateway.is_some(),
        plan_taken: false,
        failed_tool: None,
        plan_text: String::new(),
        usage: None,
        open: HashMap::new(),
        waiting: JoinSet::new(),
    };
    let hello = json!({
        "protocolVersion": 1,
        "clientCapabilities":
            launch::capabilities(!turn.additional_directories.is_empty()),
        "clientInfo": { "name": "saint", "version": env!("CARGO_PKG_VERSION") },
    });
    let hello = client
        .call("initialize", hello, Limit::Total(INITIALIZE_LIMIT))
        .await;
    let greeted = hello.is_ok();
    let mut prompting = false;
    let ended = match hello {
        Ok(agent) => match client.prepare(&agent, &env, cwd).await {
            Ok(()) => {
                prompting = true;
                client.work(idle_limit(&env)).await
            }
            Err(stop) => Err(stop),
        },
        Err(stop) => Err(stop),
    };
    if prompting && matches!(ended, Err(Stop::Interrupted | Stop::TimedOut(_))) {
        client.leave(client.next_id - 1).await;
    }
    let answered = !client.out.text.is_empty() || client.out.segment.sealed_any;
    drop(client);
    let _ = child.kill().await;
    let failed = |message: String| {
        if greeted {
            Outcome::Failed(message)
        } else {
            Outcome::Unavailable(message)
        }
    };
    match ended {
        Ok(outcome) => outcome,
        Err(Stop::Interrupted) => Outcome::Interrupted,
        Err(Stop::Refused { message, .. } | Stop::Broken(message)) => failed(message),
        Err(Stop::TimedOut(waited)) if prompting => failed(format!(
            "{NAME} stopped responding (no activity for {}s); the turn was timed out.",
            waited.as_secs()
        )),
        Err(Stop::TimedOut(waited)) => failed(format!(
            "{NAME} did not answer within {}s while the session was starting.",
            waited.as_secs()
        )),
        Err(Stop::Closed) if answered => Outcome::Completed,
        Err(Stop::Closed) => {
            // A grandchild may hold stderr open after the agent is gone.
            let said = tokio::time::timeout(Duration::from_secs(1), errors).await;
            let said = said.ok().and_then(Result::ok).unwrap_or_default();
            failed(if said.is_empty() {
                format!("{NAME} ACP closed before completing the turn.")
            } else {
                said
            })
        }
    }
}
