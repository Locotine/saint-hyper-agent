//! One turn of OpenCode, over the HTTP API and event stream of `opencode serve` (TypeScript
//! `OpenCodeAdapter.ts`). The turn speaks version 1 of the protocol; [`api`] and [`v2`] translate
//! for a server of version 2.
//!
//! OpenCode keeps its sessions on disk, so the server only has to live as long as the turn: the
//! next turn opens the same session in a new one. Events describe the state of a message part,
//! which makes reading one twice harmless; that is how a lost event is made up for.

mod api;
mod discovery;
mod rules;
mod server;
mod sessions;
mod subagents;
#[cfg(all(test, unix))]
mod tests;
mod v2;

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use base64::Engine;
use saint_providers::process_tree::Members;
use serde_json::{json, Value};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::Instant,
};

use super::{
    acp::{Outcome, Output},
    claude_requests::Answer,
    emit_activity, emit_tasks, emit_tool_row,
    turn_tasks::{TaskCommand, TaskRequest},
    user_requests::{Answered, Asker, UserRequests},
};
use crate::{
    codex_notices, provider_requests::SaintTools, provider_runtime::LiveMessage, AppState,
};
use server::{error_message, Events, NoServer, Refused, Server};

const NAME: &str = "OpenCode";
const PROVIDER: &str = "opencode";
/// Silence after which Saint asks whether the session still works.
const CHECK_AFTER: Duration = Duration::from_secs(15);
/// How many such questions in a row may stay without an answer. A busy OpenCode can be slow, and
/// the events still say when the turn ends.
const UNANSWERED_CHECKS: usize = 3;
/// Time for a session to wake up after what it waited for has ended.
const WAKES_WITHIN: Duration = Duration::from_secs(2);
/// OpenCode may report an idle session between a tool call and the next step.
const IDLE_GRACE: Duration = Duration::from_secs(10);
/// The context window is nice to know, not worth a long wait.
const MODELS_LIMIT: Duration = Duration::from_secs(3);
/// How long a stopped session gets to save its state.
const LEAVE_LIMIT: Duration = Duration::from_millis(2_500);
const RECONNECT_AFTER_MS: [u64; 4] = [250, 1_000, 2_500, 5_000];
/// How many of the last messages make up for lost events.
const REPLAYED_MESSAGES: usize = 100;
/// How deep a subagent may be nested below the turn's session.
const MAX_DEPTH: usize = 8;

pub(crate) use discovery::offers;
pub(crate) use sessions::{ask, compact, read, Question, SavedMessage, COMPACT_LIMIT};

/// How to reach the OpenCode of one account.
pub(crate) struct Account {
    binary: PathBuf,
    /// Variables set for the account.
    pub environment: Vec<(String, String)>,
    /// The server the account names, and its password. Saint starts one otherwise.
    external: Option<(String, Option<String>)>,
    experimental_web_sockets: bool,
}

impl Account {
    pub fn of(
        config: &crate::config::ServerConfig,
        settings: &Value,
        instance_id: &str,
        binary: PathBuf,
    ) -> Self {
        let own = &settings["providerInstances"][instance_id]["config"];
        let shared = &settings["providers"]["opencode"];
        let web_sockets = "experimentalWebSockets";
        Self {
            binary,
            environment: crate::provider_accounts::environment(config, settings, instance_id),
            external: Self::external(settings, instance_id),
            experimental_web_sockets: own.get(web_sockets).unwrap_or(&shared[web_sockets]) == true,
        }
    }

    /// [`Self::of`] with what a model on the account's own server needs.
    pub fn for_model(
        config: &crate::config::ServerConfig,
        settings: &Value,
        instance_id: &str,
        binary: PathBuf,
        model: Option<&str>,
    ) -> Result<Self, String> {
        let mut account = Self::of(config, settings, instance_id, binary);
        let variables = crate::self_hosted_models::turn_env(settings, instance_id, model)?;
        if account.external.is_some() && !variables.is_empty() {
            return Err("Self-hosted models need the OpenCode server that Saint starts. Clear the server URL of this OpenCode account to use one.".into());
        }
        let variables = variables.into_iter();
        let variables = variables.map(|(name, value)| (name.to_string(), value));
        account.environment.extend(variables);
        Ok(account)
    }

    /// Runs `model` with the chosen context window. OpenCode takes a model's limits only as a
    /// whole and only when its server starts, so the others come from what it said before.
    pub async fn limit_window(
        &mut self,
        state: &Arc<AppState>,
        instance_id: &str,
        cwd: &Path,
        model: &str,
        window: &str,
    ) {
        let Some(tokens) = saint_providers::context_window::tokens(window) else {
            return;
        };
        if self.external.is_some() {
            return;
        }
        let limits = match discovery::offers(state, instance_id, cwd, false).await {
            Ok((offers, _)) => offers["limits"][model].clone(),
            Err(error) => {
                tracing::warn!(%error, "{NAME} did not say its limits, so its usual window stays");
                return;
            }
        };
        const CONFIG: &str = "OPENCODE_CONFIG_CONTENT";
        let own = self.environment.iter().rev().find(|(name, _)| name == CONFIG);
        let own = own.map(|(_, value)| value.clone()).or_else(|| std::env::var(CONFIG).ok());
        if let Some(config) = rules::with_window(own.as_deref(), model, &limits, tokens) {
            self.environment.push((CONFIG.to_string(), config));
        }
    }

    /// The address and password of a server that Saint does not start.
    pub fn external(settings: &Value, instance_id: &str) -> Option<(String, Option<String>)> {
        let (url, password) = ("serverUrl", "serverPassword");
        crate::provider_instances::opencode_server(settings, instance_id, url, password)
    }
}

pub(crate) struct OpenCodeTurn<'a> {
    pub state: &'a Arc<AppState>,
    pub account: Account,
    pub thread_id: &'a str,
    pub turn_id: &'a str,
    pub cwd: Option<&'a str>,
    pub model: Option<&'a str>,
    pub variant: Option<&'a str>,
    pub agent: Option<&'a str>,
    pub runtime_mode: &'a str,
    pub plan_mode: bool,
    pub resume_id: Option<&'a str>,
    /// What Saint says before the user's prompt.
    pub preamble: &'a str,
    pub prompt: &'a str,
    /// What Saint says besides a command.
    pub aside: Option<&'a str>,
    pub images: &'a [(PathBuf, String)],
    /// URL and token of Saint's MCP server.
    pub gateway: Option<(&'a str, &'a str)>,
    pub connectors: &'a [(String, String)],
}

impl OpenCodeTurn<'_> {
    /// Whether OpenCode may not act on its own.
    fn asks(&self) -> bool {
        self.plan_mode || self.runtime_mode != "full-access"
    }
}

/// Why a turn did not reach its end.
enum Stop {
    Interrupted,
    Broken(String),
    /// Like `Broken`, but the server has not answered at all.
    Unanswered(String),
}

impl From<Refused> for Stop {
    fn from(refused: Refused) -> Self {
        match refused.status {
            Some(_) => Self::Broken(refused.message),
            None => Self::Unanswered(refused.message),
        }
    }
}

/// What an event means for the turn.
#[derive(PartialEq)]
enum Turn {
    Goes,
    /// The session has nothing more to do, unless its last step asks for another one.
    Idle,
    /// The last subagent is done, and the session may still react to that.
    Settles,
    /// Nothing is at work.
    Rests,
    Done,
}

/// A request of OpenCode that waits for the user.
enum Asked {
    Permission(Value),
    Questions(Value),
}

/// A text or reasoning part, and how much of it the thread has.
struct Said {
    message: String,
    thinks: bool,
    text: String,
}

struct Session<'a> {
    turn: &'a OpenCodeTurn<'a>,
    out: Output<'a>,
    server: &'a Server,
    id: String,
    /// The newest message before this turn; ids sort by age.
    before: String,
    /// Sessions of the turn's subagents.
    children: HashSet<String>,
    /// Which messages of the turn are the assistant's.
    roles: HashMap<String, bool>,
    /// Parts that came before their message.
    early: HashMap<String, Vec<Value>>,
    said: HashMap<String, Said>,
    last_part: String,
    calls: crate::tool_rows::OpenCodeCalls,
    subagents: subagents::Subagents,
    costs: HashMap<String, f64>,
    usage: Option<Value>,
    /// What the server knows about its models, once it was needed.
    models: Option<Value>,
    /// A command OpenCode carries out; its answer comes when the session is done.
    command: Option<JoinHandle<Result<(), Refused>>>,
    translator: v2::Translator,
    /// What the turn's sessions still have to do, which only version 2 tells.
    work: v2::Work,
    /// The rules of the session.
    rules: Vec<Value>,
    open: UserRequests<Asked>,
    /// Requests that got their answer, which OpenCode may still list for a moment.
    answered: HashSet<String>,
    saint_tools: SaintTools,
    /// The last step ended in a tool call, so another should follow.
    expects_step: bool,
    refused_tool: bool,
    working: bool,
    plan_text: String,
    /// The waiting messages OpenCode was given and has not read.
    unread: Vec<Unread>,
}

/// A message that waits in Saint's queue until OpenCode has read it.
struct Unread {
    message_id: String,
    /// Empty until OpenCode has named it.
    inbox_id: String,
    text: String,
}

/// An image as OpenCode takes it.
fn image_part(path: &Path, mime: &str) -> Result<Value, String> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let bytes = std::fs::read(path)
        .map_err(|error| format!("Failed to read the attached image {name}: {error}"))?;
    let data = base64::engine::general_purpose::STANDARD.encode(bytes);
    let url = format!("data:{mime};base64,{data}");
    Ok(json!({ "type": "file", "mime": mime, "filename": name, "url": url }))
}

/// Ids become part of a path.
fn is_session_id(id: &str) -> bool {
    let fits = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    !id.is_empty() && id.chars().all(fits)
}

fn text(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// The error of a prompt that no longer fits, which OpenCode answers by compacting.
fn is_overflow(error: &Value) -> bool {
    if error["name"] == "ContextOverflowError" {
        return true;
    }
    let said = error_message(error).unwrap_or_default().to_lowercase();
    let has = |parts: &[&str]| parts.iter().any(|part| said.contains(part));
    has(&["context", "token"])
        && has(&[
            "overflow",
            "too large",
            "maximum context",
            "context length",
            "size limit",
        ])
}

/// Why a command did not work. Never returns for one that did.
async fn refusal(command: &mut Option<JoinHandle<Result<(), Refused>>>) -> Refused {
    if let Some(running) = command {
        let ended = running.await;
        *command = None;
        if let Ok(Err(refused)) = ended {
            return refused;
        }
    }
    std::future::pending().await
}

impl<'a> Session<'a> {
    fn asker(&self) -> Asker<'a> {
        Asker {
            state: self.turn.state,
            thread_id: self.turn.thread_id,
            turn_id: self.turn.turn_id,
        }
    }

    fn note(&self, notice: codex_notices::Notice) {
        let (tone, kind, summary, payload) = notice;
        let turn = self.turn;
        emit_activity(
            turn.state,
            turn.thread_id,
            turn.turn_id,
            tone,
            kind,
            &summary,
            payload,
        );
    }

    // -----------------------------------------------------------------------
    // Before the prompt
    // -----------------------------------------------------------------------

    /// Opens the thread's session, or a new one, with the access this turn has.
    async fn open_session(&mut self) -> Result<(), Stop> {
        let turn = self.turn;
        let reaches_subagents = self.server.is_own() || self.server.is_v2();
        let rules = rules::rules(turn.runtime_mode, turn.plan_mode, reaches_subagents);
        let Some(id) = turn.resume_id else {
            let title = format!("Saint {}", turn.thread_id);
            let session = self.server.create_session(&title, &rules).await?;
            let id = text(&session["id"])
                .ok_or_else(|| Stop::Broken(format!("{NAME} opened a session without an id.")))?;
            self.keep_id(id);
            self.rules = rules;
            return Ok(());
        };
        if !is_session_id(id) {
            return Err(Stop::Broken(format!("{NAME} session id is not valid.")));
        }
        let session = self.server.session(id).await;
        let session = session.map_err(|refused| match refused.status {
            Some(404) => Stop::Broken(format!("{NAME} could not resume the requested native session. Saint refused the fresh fallback to avoid silently losing conversation context. ({})", refused.message)),
            _ => refused.into(),
        })?;
        self.keep_id(id);
        // The last rule that fits decides.
        if rules::in_force(&session["permission"], &rules) {
            self.rules = session["permission"]
                .as_array()
                .cloned()
                .unwrap_or_default();
        } else {
            self.server.add_rules(id, &[], &rules).await?;
            self.rules = rules;
        }
        if let Some(last) = self.server.last_message_id(id).await? {
            self.before = last;
        }
        Ok(())
    }

    fn keep_id(&mut self, id: &str) {
        self.id = id.to_string();
        *self.out.resume_id = Some(id.to_string());
    }

    /// Gives the session Saint's tools. OpenCode's list of MCP servers belongs to the whole
    /// server, so only one that is the turn's own gets the turn's token.
    async fn add_tools(&self) {
        let Some((url, token)) = self.turn.gateway.filter(|_| self.server.is_own()) else {
            return;
        };
        let connectors = self.turn.connectors.iter();
        let all = std::iter::once(("saint", url))
            .chain(connectors.map(|(name, url)| (name.as_str(), url.as_str())));
        let added = all.map(|(name, url)| async move {
            if let Err(problem) = self.server.add_mcp(name, url, token).await {
                tracing::warn!(server = name, %problem, "OpenCode MCP server is not available");
            }
        });
        futures_util::future::join_all(added).await;
    }

    fn prompt(&self) -> Result<Value, Stop> {
        let turn = self.turn;
        let mut said = turn.prompt.trim().to_string();
        if turn.plan_mode {
            said = rules::plan_prompt(&said);
        }
        let said = format!("{}{said}", turn.preamble);
        let mut parts = Vec::new();
        if !said.trim().is_empty() {
            parts.push(json!({ "type": "text", "text": said }));
        }
        for (path, mime) in turn.images {
            parts.push(image_part(path, mime).map_err(Stop::Broken)?);
        }
        if parts.is_empty() {
            return Err(Stop::Broken(format!(
                "{NAME} turns require text input or at least one attachment."
            )));
        }
        if let Some(aside) = turn.aside {
            // A command takes files, and no text but its arguments.
            let data = base64::engine::general_purpose::STANDARD.encode(aside);
            parts.push(json!({
                "type": "file", "mime": "text/plain", "filename": "stopped_calls.txt",
                "url": format!("data:text/plain;base64,{data}"),
            }));
        }
        // The mode names the agent: a user's own default may be the planning one.
        let picked = turn.agent.map(str::trim).filter(|agent| !agent.is_empty());
        let agent = match picked {
            _ if turn.plan_mode => "plan",
            Some(agent) if agent != "plan" => agent,
            _ => "build",
        };
        let mut prompt = json!({ "agent": agent, "parts": parts });
        if let Some(model) = rules::model(turn.model).map_err(Stop::Broken)? {
            prompt["model"] = model;
        }
        let variant = turn.variant.map(str::trim);
        if let Some(variant) = variant.filter(|v| !matches!(*v, "" | "auto" | "default")) {
            prompt["variant"] = json!(variant);
        }
        Ok(prompt)
    }

    /// Everything up to and with the prompt.
    async fn start(&mut self) -> Result<Events, Stop> {
        let prompt = self.prompt()?;
        if self.slash().is_some() {
            self.server.load().await?;
        }
        self.add_tools().await;
        let events = self.server.events().await?;
        self.open_session().await?;
        let Some((name, arguments)) = self.as_command().await else {
            self.server.prompt(&self.id, &prompt).await?;
            return Ok(events);
        };
        let (session, server) = (self.id.clone(), self.server.link());
        let (name, arguments) = (name.to_string(), arguments.to_string());
        self.command = Some(tokio::spawn(async move {
            server.command(&session, &name, &arguments, &prompt).await
        }));
        Ok(events)
    }

    /// A prompt that names one of OpenCode's commands, as its name and arguments. Planning has
    /// instructions of its own to give, so there it stays text.
    async fn as_command(&self) -> Option<(&'a str, &'a str)> {
        let said = self.slash()?;
        let (name, arguments) = said.split_once(char::is_whitespace).unwrap_or((said, ""));
        let commands = self.server.commands().await.ok()?;
        let mut commands = commands.as_array()?.iter();
        commands.find(|command| command["name"] == name)?;
        Some((name, arguments.trim()))
    }

    fn slash(&self) -> Option<&'a str> {
        let said = self.turn.prompt.trim();
        said.strip_prefix('/').filter(|_| !self.turn.plan_mode)
    }

    // -----------------------------------------------------------------------
    // What OpenCode asks
    // -----------------------------------------------------------------------

    /// Whether a session works for this turn. A subagent's request can come before the event
    /// that names its session.
    async fn is_child(&mut self, session: &str) -> bool {
        if self.children.contains(session) {
            return true;
        }
        if self.server.is_own() {
            return self.children.insert(session.to_string());
        }
        let mut line = vec![session.to_string()];
        while line.len() <= MAX_DEPTH {
            let last = &line[line.len() - 1];
            let Ok(found) = self.server.session(last).await else {
                return false;
            };
            let Some(parent) = text(&found["parentID"]) else {
                return false;
            };
            if parent == self.id || self.children.contains(parent) {
                self.children.extend(line);
                return true;
            }
            line.push(parent.to_string());
        }
        false
    }

    async fn permission(&mut self, asked: &Value) -> Result<(), Stop> {
        let Some(id) = text(&asked["id"]) else {
            return Ok(());
        };
        if self.open.contains(id) || self.answered.contains(id) {
            return Ok(());
        }
        let turn = self.turn;
        let name = text(&asked["permission"]).unwrap_or("tool");
        let decided = if turn.plan_mode {
            Some("reject")
        } else {
            let allowed = turn.runtime_mode == "full-access"
                || rules::saint_tool(name).is_some_and(|tool| self.saint_tools.allow(tool));
            allowed.then_some("once")
        };
        if let Some(reply) = decided {
            self.answered.insert(id.to_string());
            self.refused_tool |= reply == "reject";
            return self
                .server
                .reply_permission(asked, reply)
                .await
                .map_err(|refused| {
                    Stop::Broken(format!(
                        "{NAME} could not apply its permission policy: {}",
                        refused.message
                    ))
                });
        }
        let patterns: Vec<&str> = asked["patterns"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(text)
            .collect();
        let detail = if patterns.is_empty() {
            name.to_string()
        } else {
            patterns.join("\n")
        };
        let params = json!({ "toolName": name });
        let (key, asker) = (id.to_string(), self.asker());
        let kept = Asked::Permission(asked.clone());
        self.open
            .approve(
                asker,
                key,
                rules::request_type(name),
                &detail,
                &params,
                kept,
            )
            .await
            .map_err(|_| Stop::Interrupted)
    }

    async fn questions(&mut self, asked: &Value) -> Result<(), Stop> {
        let Some(id) = text(&asked["id"]) else {
            return Ok(());
        };
        if self.open.contains(id) || self.answered.contains(id) {
            return Ok(());
        }
        let Some(questions) = rules::questions(asked) else {
            self.answered.insert(id.to_string());
            self.refused_tool |= self.server.is_v2();
            self.server.reject_question(asked).await?;
            return Ok(());
        };
        let (key, asker) = (id.to_string(), self.asker());
        let kept = Asked::Questions(asked.clone());
        self.open
            .question(asker, key, &questions, kept)
            .await
            .map_err(|_| Stop::Interrupted)
    }

    /// Passes the user's answer on and records that OpenCode has it.
    async fn answer(&mut self, answered: Answered<Asked>) -> Result<(), Stop> {
        let sent = match (&answered.data, &answered.answer) {
            (Asked::Permission(asked), Answer::Decision(decision)) => {
                let id = asked["id"].as_str().unwrap_or_default();
                let reply = match decision.as_str() {
                    "accept" => "once",
                    "acceptForSession" => "always",
                    _ => "reject",
                };
                self.answered.insert(id.to_string());
                self.refused_tool |= reply == "reject";
                let sent = self.server.reply_permission(asked, reply).await;
                if let (Ok(()), "always") = (&sent, reply) {
                    self.allow_from_now_on(asked).await;
                }
                sent
            }
            (Asked::Questions(asked), Answer::Answers(answers)) => {
                let id = asked["id"].as_str().unwrap_or_default();
                self.answered.insert(id.to_string());
                match rules::question_answers(asked, answers) {
                    Some(answers) => match self.server.answer_question(asked, &answers).await {
                        Ok(Some(problem)) => {
                            self.refused_tool = true;
                            let summary = "Runtime warning";
                            let notice =
                                codex_notices::warning(&problem, summary, &json!({}), json!({}));
                            self.note(notice);
                            Ok(())
                        }
                        sent => sent.map(|_| ()),
                    },
                    None => {
                        self.refused_tool |= self.server.is_v2();
                        self.server.reject_question(asked).await
                    }
                }
            }
            _ => return Ok(()),
        };
        let sent = sent.map_err(|refused| refused.message);
        answered.settle(self.asker(), sent).map_err(Stop::Broken)
    }

    /// OpenCode forgets what it may always do when its server stops, so the session keeps it.
    async fn allow_from_now_on(&mut self, asked: &Value) {
        let patterns = asked["always"].as_array().into_iter().flatten();
        let rules: Vec<Value> = patterns
            .filter_map(text)
            .map(|pattern| {
                json!({ "permission": asked["permission"], "pattern": pattern, "action": "allow" })
            })
            .collect();
        if rules.is_empty() {
            return;
        }
        let mut kept = self.server.add_rules(&self.id, &self.rules, &rules).await;
        // Subagents at work have their own copy of the rules in version 2.
        let asker = text(&asked["sessionID"]).filter(|asker| *asker != self.id);
        if let (Some(asker), true) = (asker, self.server.is_v2()) {
            kept = kept.and(self.server.add_rules(asker, &self.rules, &rules).await);
        }
        self.rules.extend(rules);
        if let Err(refused) = kept {
            tracing::warn!(problem = %refused.message, "OpenCode did not keep a session approval");
        }
    }

    /// Reads the requests that are open now, whose events may be lost.
    async fn read_requests(&mut self) -> Result<(), Stop> {
        let (permissions, questions) = self.server.requests().await?;
        for asked in &permissions {
            self.asked(asked, false).await?;
        }
        for asked in &questions {
            self.asked(asked, true).await?;
        }
        Ok(())
    }

    async fn asked(&mut self, asked: &Value, questions: bool) -> Result<(), Stop> {
        let session = asked["sessionID"].as_str().unwrap_or_default().to_string();
        if session != self.id && !self.is_child(&session).await {
            return Ok(());
        }
        if questions {
            self.questions(asked).await
        } else {
            self.permission(asked).await
        }
    }

    // -----------------------------------------------------------------------
    // What OpenCode reports
    // -----------------------------------------------------------------------

    /// Takes an event in, whatever the version of the server.
    async fn hear(&mut self, event: &Value) -> Result<Turn, Stop> {
        if !self.server.is_v2() {
            return self.event(event).await;
        }
        for event in self.translator.translate(event) {
            self.event(&event).await?;
        }
        let session = event["data"]["sessionID"].as_str().unwrap_or_default();
        let own = session == self.id;
        if !own && !self.children.contains(session) {
            return Ok(Turn::Rests);
        }
        if !own {
            self.subagent_ended(event);
        }
        if own && event["type"] == "session.inbox.delivered" {
            self.was_read(event["data"]["inboxID"].as_str().unwrap_or_default()).await;
        }
        let had_work = !self.work.is_done();
        self.work.on_event(event);
        let done = self.work.is_done();
        match event["type"].as_str().unwrap_or_default() {
            "session.compaction.started" if own => self.note(codex_notices::compaction(false)),
            "session.execution.failed" if own => {
                let message = error_message(&event["data"]["error"]);
                let message = message.unwrap_or("OpenCode session failed.");
                return Err(Stop::Broken(message.to_string()));
            }
            // A refusal ends the turn as well, which is no fault of anyone.
            "session.execution.interrupted" if own => {
                return if self.refused_tool {
                    Ok(Turn::Done)
                } else {
                    Err(Stop::Interrupted)
                };
            }
            "session.execution.succeeded" if own && done => return Ok(Turn::Done),
            _ => {}
        }
        Ok(match (had_work, done) {
            (true, true) => Turn::Settles,
            (false, true) => Turn::Rests,
            _ => Turn::Goes,
        })
    }

    async fn event(&mut self, event: &Value) -> Result<Turn, Stop> {
        let kind = event["type"].as_str().unwrap_or_default();
        let props = &event["properties"];
        match kind {
            "permission.asked" => {
                self.asked(props, false).await?;
                return Ok(Turn::Goes);
            }
            "question.asked" => {
                self.asked(props, true).await?;
                return Ok(Turn::Goes);
            }
            "permission.replied" | "question.replied" | "question.rejected" => {
                let id = props["requestID"].as_str().unwrap_or_default();
                let asker = self.asker();
                self.open.withdraw(asker, id).await;
                return Ok(Turn::Goes);
            }
            "session.created" => {
                let info = &props["info"];
                let parent = info["parentID"].as_str().unwrap_or_default();
                if parent == self.id || self.children.contains(parent) {
                    self.children.extend(text(&info["id"]).map(str::to_string));
                }
                return Ok(Turn::Goes);
            }
            _ => {}
        }
        let session = [
            &props["sessionID"],
            &props["info"]["sessionID"],
            &props["part"]["sessionID"],
        ];
        let session = session.into_iter().find_map(text).unwrap_or_default();
        if self.children.contains(session) {
            if kind == "message.part.updated" && props["part"]["type"] == "tool" {
                self.tool(&props["part"]);
            } else {
                let emit_delta = self.out.emit_delta;
                self.subagents
                    .hear(self.turn, emit_delta, session, kind, props);
            }
            return Ok(Turn::Goes);
        }
        if session != self.id {
            return Ok(Turn::Goes);
        }
        match kind {
            "message.updated" => self.message(&props["info"]).await,
            "message.part.updated" => self.part(&props["part"]),
            "message.part.delta" => self.delta(props),
            "todo.updated" => {
                if let Some(tasks) = crate::task_lists::from_acp_todos(&props["todos"]) {
                    let turn = self.turn;
                    emit_tasks(turn.state, turn.thread_id, turn.turn_id, tasks);
                }
            }
            "session.compacted" => self.note(codex_notices::compaction(true)),
            "session.status" => match props["status"]["type"].as_str() {
                Some("busy") => self.working = true,
                Some("retry") => {
                    let status = &props["status"];
                    let message = text(&status["message"]).unwrap_or("Provider runtime error");
                    let extra = json!({ "willRetry": true });
                    let summary = "Provider retrying";
                    self.note(codex_notices::warning(message, summary, status, extra));
                }
                Some("idle") if self.working => return Ok(Turn::Idle),
                _ => {}
            },
            "session.idle" if self.working => return Ok(Turn::Idle),
            "session.error" => {
                let error = &props["error"];
                if is_overflow(error) {
                    self.note(codex_notices::compaction(false));
                } else if error["name"] != "MessageAbortedError" {
                    let message = error_message(error).unwrap_or("OpenCode session failed.");
                    return Err(Stop::Broken(message.to_string()));
                }
            }
            _ => {}
        }
        Ok(Turn::Goes)
    }

    async fn message(&mut self, info: &Value) {
        let Some(id) = text(&info["id"]).filter(|id| *id > self.before.as_str()) else {
            return;
        };
        let answers = info["role"] == "assistant";
        self.roles.insert(id.to_string(), answers);
        let early = self.early.remove(id).unwrap_or_default();
        for part in early {
            self.part(&part);
        }
        if !answers {
            return;
        }
        if let Some(finish) = text(&info["finish"]) {
            let finish = finish.to_lowercase().replace('_', "-");
            self.expects_step = matches!(
                finish.as_str(),
                "tool-call" | "tool-calls" | "function-call"
            );
        }
        if let Some(cost) = info["cost"].as_f64().filter(|c| c.is_finite() && *c >= 0.0) {
            self.costs.insert(id.to_string(), cost);
        }
        let usage = |max| crate::token_usage::opencode_usage_snapshot(&info["tokens"], max);
        if usage(None).is_none() {
            return;
        }
        if self.models.is_none() {
            let asked = self.server.providers();
            let known = tokio::time::timeout(MODELS_LIMIT, asked).await;
            self.models = Some(known.ok().and_then(Result::ok).unwrap_or_default());
        }
        let slug = |key: &str| info[key].as_str().unwrap_or_default();
        let models = self.models.as_ref().unwrap_or(&Value::Null);
        let usage = usage(rules::context_limit(
            models,
            slug("providerID"),
            slug("modelID"),
        ));
        if usage == self.usage {
            return;
        }
        self.usage.clone_from(&usage);
        let session = Some(self.id.as_str());
        let payload = usage
            .and_then(|usage| crate::token_usage::context_window_payload(usage, PROVIDER, session));
        if let Some(payload) = payload {
            let summary = "Context usage updated".to_string();
            self.note(("info", "context-window.updated", summary, payload));
        }
    }

    fn part(&mut self, part: &Value) {
        let (Some(id), Some(message)) = (text(&part["id"]), text(&part["messageID"])) else {
            return;
        };
        if message <= self.before.as_str() {
            return;
        }
        match part["type"].as_str().unwrap_or_default() {
            "tool" => self.tool(part),
            "compaction" => self.note(codex_notices::compaction(false)),
            kind @ ("text" | "reasoning") => {
                match self.roles.get(message) {
                    Some(true) => {}
                    Some(false) => return,
                    None => {
                        let early = self.early.entry(message.to_string()).or_default();
                        early.push(part.clone());
                        return;
                    }
                }
                // OpenCode's own remarks to its interface.
                if part["synthetic"] == true || part["ignored"] == true {
                    return;
                }
                let whole = part["text"].as_str().unwrap_or_default();
                let known = self.said.entry(id.to_string()).or_insert_with(|| Said {
                    message: message.to_string(),
                    thinks: kind == "reasoning",
                    text: String::new(),
                });
                let new = whole.strip_prefix(known.text.as_str()).unwrap_or_default();
                let new = new.to_string();
                self.say(id, &new);
            }
            _ => {}
        }
    }

    fn delta(&mut self, props: &Value) {
        // A part that is not known yet arrives whole later.
        let id = props["partID"].as_str().unwrap_or_default();
        let known = self.said.get(id);
        let known = known.is_some_and(|said| props["messageID"] == said.message.as_str());
        if known && props["field"] == "text" {
            self.say(id, props["delta"].as_str().unwrap_or_default());
        }
    }

    fn say(&mut self, id: &str, new: &str) {
        let Some(part) = self.said.get_mut(id).filter(|_| !new.is_empty()) else {
            return;
        };
        part.text.push_str(new);
        let turn = self.turn;
        if part.thinks {
            self.out
                .think(turn.state, turn.thread_id, turn.turn_id, new);
            return;
        }
        if self.last_part != id {
            self.last_part = id.to_string();
            self.out.segment.mark_break();
        }
        if turn.plan_mode {
            self.plan_text.push_str(new);
        }
        self.out.work(turn.state, turn.thread_id, turn.turn_id);
        self.out.say(turn.state, turn.thread_id, turn.turn_id, new);
    }

    fn tool(&mut self, part: &Value) {
        let child = crate::tool_rows::opencode_subagent(part);
        let turn = self.turn;
        let asker = part["sessionID"].as_str().unwrap_or_default();
        let nested = self.children.contains(asker);
        if let Some(child) = child.filter(|child| *child != self.id) {
            self.children.insert(child.to_string());
            let opener = nested.then_some(asker);
            self.subagents.started(turn, child, opener, part);
        }
        if nested {
            return self.subagents.tool(turn, asker, part);
        }
        self.out.work(turn.state, turn.thread_id, turn.turn_id);
        self.out.segment.mark_break();
        if let Some(row) = self.calls.on_part(part, std::time::Instant::now()) {
            emit_tool_row(turn.state, turn.thread_id, turn.turn_id, row);
        }
    }

    /// The end of a subagent that worked in the background, on the call that started it.
    fn subagent_ended(&mut self, event: &Value) {
        let state = match event["type"].as_str().unwrap_or_default() {
            "session.execution.succeeded" => "completed",
            "session.execution.failed" => "failed",
            "session.execution.interrupted" => "stopped",
            _ => return,
        };
        let session = event["data"]["sessionID"].as_str().unwrap_or_default();
        if let Some(part) = self.subagents.ended(session, state) {
            self.tool(&part);
        }
    }

    // -----------------------------------------------------------------------
    // The turn
    // -----------------------------------------------------------------------

    /// Reads what the session holds, to make up for lost events. Returns whether it still works.
    async fn check(&mut self) -> Result<bool, Stop> {
        let active = self.server.active().await?;
        // Version 2 lets subagents go on while the session rests.
        let works = active.contains(&self.id)
            || (self.server.is_v2() && self.children.iter().any(|child| active.contains(child)));
        self.working |= works;
        let messages = self.server.messages(&self.id, REPLAYED_MESSAGES).await?;
        for message in &messages {
            self.message(&message["info"]).await;
            for part in message["parts"].as_array().into_iter().flatten() {
                if part["type"] != "compaction" {
                    self.part(part);
                }
            }
        }
        if works {
            self.read_requests().await?;
        }
        Ok(works)
    }

    /// Stops one subagent, the only task command OpenCode has.
    async fn control(&mut self, request: TaskRequest) {
        let answer = match request.command {
            TaskCommand::StopAgent(session) if self.children.contains(&session) => {
                self.subagents.stop(&session, true);
                let stopped = self.server.abort(&session).await;
                if stopped.is_err() {
                    self.subagents.stop(&session, false);
                }
                stopped.map(|()| Value::Null).map_err(|refused| refused.message)
            }
            TaskCommand::StopAgent(_) => Err("OpenCode does not know this subagent.".into()),
            _ => Err("Provider 'opencode' does not support this for a provider task.".into()),
        };
        let _ = request.reply.send(answer);
    }

    /// Gives the session a message while it works.
    async fn steer(&mut self, steer: LiveMessage) {
        let images = steer.images.iter().map(|(path, mime)| image_part(path, mime));
        let sent = match images.collect::<Result<Vec<_>, _>>() {
            Ok(files) => {
                // Known before the answer: the turn may be stopped while it is on its way.
                if let Some(message_id) = &steer.waiting_id {
                    self.unread.push(Unread {
                        message_id: message_id.clone(),
                        inbox_id: String::new(),
                        text: steer.text.clone(),
                    });
                }
                let sent = self.server.steer(&self.id, &steer.text, &files).await;
                sent.map_err(|refused| refused.message)
            }
            Err(problem) => Err(problem),
        };
        match (sent, steer.waiting_id) {
            (Ok(inbox_id), waiting) => {
                self.work.expects(&inbox_id);
                if let Some(last) = self.unread.last_mut().filter(|_| waiting.is_some()) {
                    last.inbox_id = inbox_id;
                }
            }
            // It is still in the queue and gets a turn of its own.
            (Err(problem), Some(message_id)) => {
                self.unread.retain(|unread| unread.message_id != message_id);
                tracing::warn!(%problem, "OpenCode did not take a message during its turn");
            }
            (Err(problem), None) => {
                let notice =
                    codex_notices::warning(&problem, "Runtime warning", &json!({}), json!({}));
                self.note(notice);
            }
        }
    }

    async fn was_read(&mut self, inbox_id: &str) {
        let at = self.unread.iter().position(|unread| unread.inbox_id == inbox_id);
        if let Some(at) = at.filter(|_| !inbox_id.is_empty()) {
            let read = self.unread.remove(at);
            let turn = self.turn;
            super::waiting_message_read(turn.state, turn.thread_id, &read.message_id).await;
        }
    }

    /// Takes back what the session has not read: OpenCode keeps it for the next turn, which gets
    /// it from Saint's queue as well.
    async fn take_back_unread(&mut self) {
        if self.unread.is_empty() {
            return;
        }
        let waiting = match self.server.inbox(&self.id).await {
            Ok(waiting) => waiting,
            Err(refused) => {
                tracing::warn!(problem = %refused.message, "Could not read the OpenCode inbox");
                return;
            }
        };
        for unread in std::mem::take(&mut self.unread) {
            let named = |(id, said): &&(String, String)| {
                *id == unread.inbox_id || (unread.inbox_id.is_empty() && *said == unread.text)
            };
            let Some((id, _)) = waiting.iter().find(named) else {
                // Read, but the news of it did not arrive any more.
                if !unread.inbox_id.is_empty() {
                    let turn = self.turn;
                    let id = &unread.message_id;
                    super::waiting_message_read(turn.state, turn.thread_id, id).await;
                }
                continue;
            };
            if let Err(refused) = self.server.take_back(&self.id, id).await {
                tracing::warn!(problem = %refused.message, "OpenCode kept an unread message");
            }
        }
    }

    /// Follows the session until it is done.
    async fn follow(
        &mut self,
        mut events: Events,
        steers: &mut mpsc::UnboundedReceiver<LiveMessage>,
        tasks: &mut mpsc::UnboundedReceiver<TaskRequest>,
    ) -> Result<(), Stop> {
        let mut look_at = Instant::now() + CHECK_AFTER;
        let mut unanswered = 0;
        loop {
            // The user may take any time to answer.
            let paused = !self.open.is_empty();
            tokio::select! {
                answered = self.open.answered() => {
                    self.answer(answered).await?;
                    look_at = Instant::now() + CHECK_AFTER;
                }
                refused = refusal(&mut self.command) => return Err(refused.into()),
                Some(request) = tasks.recv() => self.control(request).await,
                Some(steer) = steers.recv() => {
                    self.steer(steer).await;
                    look_at = look_at.max(Instant::now() + CHECK_AFTER);
                }
                event = events.next() => match event {
                    Some(event) => {
                        if event["type"] == "server.heartbeat" {
                            continue;
                        }
                        match self.hear(&event).await? {
                            Turn::Goes => look_at = look_at.max(Instant::now() + CHECK_AFTER),
                            Turn::Rests => {}
                            Turn::Settles => look_at = Instant::now() + WAKES_WITHIN,
                            Turn::Idle if self.expects_step && !self.refused_tool => {
                                look_at = Instant::now() + IDLE_GRACE;
                                self.working = false;
                            }
                            Turn::Idle | Turn::Done => {
                                // One that raced in is still answered in this turn.
                                steers.close();
                                let mut more = false;
                                while let Ok(steer) = steers.try_recv() {
                                    self.steer(steer).await;
                                    more = true;
                                }
                                if !more || self.work.is_done() {
                                    return Ok(());
                                }
                            }
                        }
                    }
                    None => {
                        events = self.reconnect().await?;
                        look_at = Instant::now();
                    }
                },
                _ = tokio::time::sleep_until(look_at), if !paused => {
                    let works = match self.check().await {
                        Err(Stop::Unanswered(_)) if unanswered + 1 < UNANSWERED_CHECKS => {
                            unanswered += 1;
                            look_at = Instant::now() + CHECK_AFTER;
                            continue;
                        }
                        checked => checked?,
                    };
                    unanswered = 0;
                    if works {
                        look_at = Instant::now() + CHECK_AFTER;
                    } else if self.roles.values().any(|answers| *answers) {
                        return Ok(());
                    } else {
                        return Err(Stop::Broken(format!("{NAME} took the prompt but did not answer it.")));
                    }
                }
            }
        }
    }

    async fn reconnect(&self) -> Result<Events, Stop> {
        // The end of its own server is the end of the turn.
        if !self.server.is_own() {
            for wait in RECONNECT_AFTER_MS {
                tokio::time::sleep(Duration::from_millis(wait)).await;
                if let Ok(events) = self.server.events().await {
                    return Ok(events);
                }
            }
        }
        Err(Stop::Broken(String::new()))
    }

    fn finish_plan(&mut self) {
        let turn = self.turn;
        if let Some(plan) = rules::plan(&self.plan_text).filter(|_| turn.plan_mode) {
            crate::proposed_plans::propose(turn.state, turn.thread_id, turn.turn_id, plan);
        }
    }

    /// Stops a session that still works, and lets it save its state.
    async fn leave(&mut self) {
        if let Some(command) = self.command.take() {
            command.abort();
        }
        self.open.drain();
        // Before it stops, or the session would go on with them.
        let _ = tokio::time::timeout(LEAVE_LIMIT, self.take_back_unread()).await;
        // Saint's own server only. What a command leaves behind can no longer be found later.
        let members = self.server.pid().map(Members::of).unwrap_or_default();
        let children = self.work.running().filter(|id| **id != self.id);
        let sessions = std::iter::once(&self.id).chain(children);
        let stopped = sessions.map(|session| self.server.abort(session));
        let stopped = futures_util::future::join_all(stopped);
        let _ = tokio::time::timeout(LEAVE_LIMIT, stopped).await;
        members.kill();
    }
}

/// Runs the turn and returns how it ended, with what it cost.
pub(crate) async fn run_turn(
    turn: &OpenCodeTurn<'_>,
    cancel: &mut oneshot::Receiver<()>,
    tasks: &mut mpsc::UnboundedReceiver<TaskRequest>,
    out: Output<'_>,
) -> (Outcome, Option<f64>) {
    let directory = turn.cwd.filter(|cwd| Path::new(cwd).is_dir());
    let directory = directory
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    let directory = directory.to_string_lossy();
    let opened = tokio::select! {
        biased;
        _ = &mut *cancel => return (Outcome::Interrupted, None),
        opened = Server::open(turn.state, &turn.account, &directory, turn.asks()) => opened,
    };
    let mut server = match opened {
        Ok(server) => server,
        // Another way to run it would start the conversation over.
        Err(NoServer::Unavailable(reason)) if turn.resume_id.is_none() => {
            return (Outcome::Unavailable(reason), None);
        }
        Err(NoServer::Unavailable(reason) | NoServer::Failed(reason)) => {
            return (Outcome::Failed(reason), None);
        }
    };
    turn.state.economy.own(server.pid(), turn.thread_id);
    let saint_tools = if turn.gateway.is_some() && server.is_own() {
        SaintTools::of(turn.state, turn.thread_id, turn.turn_id)
    } else {
        SaintTools::Ask
    };
    let mut session = Session {
        turn,
        out,
        server: &server,
        id: String::new(),
        before: String::new(),
        children: HashSet::new(),
        roles: HashMap::new(),
        early: HashMap::new(),
        said: HashMap::new(),
        last_part: String::new(),
        calls: Default::default(),
        subagents: subagents::Subagents::new(turn),
        costs: HashMap::new(),
        usage: None,
        models: None,
        command: None,
        translator: Default::default(),
        work: Default::default(),
        rules: Vec::new(),
        open: UserRequests::default(),
        answered: HashSet::new(),
        saint_tools,
        expects_step: false,
        refused_tool: false,
        working: false,
        plan_text: String::new(),
        unread: Vec::new(),
    };
    let (steer, mut steers) = mpsc::unbounded_channel();
    let worked = async {
        let events = session.start().await?;
        // Version 1 does not tell when it has read a message, so there they wait for the end.
        if session.server.is_v2() {
            let runtime = &turn.state.turn_runtime;
            runtime.set_steer_sender(turn.state, turn.thread_id, turn.turn_id, steer).await;
        }
        let ended = session.follow(events, &mut steers, tasks).await;
        if ended.is_ok() {
            session.take_back_unread().await;
        }
        ended
    };
    let ended = tokio::select! {
        biased;
        _ = &mut *cancel => Err(Stop::Interrupted),
        ended = worked => ended,
    };
    if ended.is_ok() {
        session.finish_plan();
    } else if !session.id.is_empty() {
        session.leave().await;
    }
    session.subagents.close(turn, ended.is_ok());
    let cost: f64 = session.costs.values().sum();
    drop(session);
    let outcome = match ended {
        Ok(()) => Outcome::Completed,
        Err(Stop::Interrupted) => Outcome::Interrupted,
        Err(Stop::Broken(message) | Stop::Unanswered(message)) if !message.is_empty() => {
            Outcome::Failed(message)
        }
        Err(Stop::Broken(_) | Stop::Unanswered(_)) => {
            let said = server.last_words().await;
            Outcome::Failed(if said.is_empty() {
                format!("The {NAME} server closed before completing the turn.")
            } else {
                format!("The {NAME} server closed before completing the turn: {said}")
            })
        }
    };
    server.stop().await;
    (outcome, (cost > 0.0).then_some(cost))
}
