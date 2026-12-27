//! Antigravity's own subagents. The protocol only reports their commands, and says a subagent is
//! done as soon as it has started. The CLI writes each conversation down step by step, so what a
//! subagent says, thinks and does is read there and goes to a child thread of its own.

use std::{
    collections::{HashSet, VecDeque},
    io::{Read, Seek, SeekFrom},
    path::PathBuf,
    time::{Duration, Instant},
};

use serde_json::{json, Map, Value};

use super::{
    super::{
        emit_activity, emit_reasoning_activity, emit_tool_row,
        native_subagents::{
            ChildConversationStreams, NativeSubagentMaterializer, SubagentIdentity,
        },
        seal_segment_message,
    },
    text, AcpTurn, EmitDelta,
};
use crate::tool_rows::AcpCalls;

/// How long after its launch a subagent has to show up.
const ARRIVAL: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 20 });

/// A call to start a subagent which is not known yet.
struct Launch {
    call: String,
    role: String,
    prompt: String,
    /// When the agent called it done. A subagent may show up before that.
    done: Option<Instant>,
}

/// One conversation: the turn's own, then its subagents.
struct Conversation {
    id: String,
    /// The conversation that started it.
    opener: usize,
    /// The thread it is shown in. `None` when it may not have one.
    thread: Option<String>,
    /// The opener's call that started it.
    call: Option<String>,
    /// How much of its log is read.
    read: u64,
    /// It worked in an earlier turn, and is shown again once it does something.
    resting: bool,
    working: bool,
    calls: AcpCalls,
    launches: Vec<Launch>,
    /// Calls without a result, in the order the results come: tool, update.
    open: VecDeque<(String, Value)>,
    /// Its commands that go on in the background. It is woken when one ends.
    tasks: HashSet<String>,
    /// What the opener's call last said of it.
    told: &'static str,
}

impl Conversation {
    fn new(id: String, opener: usize) -> Self {
        Self {
            id,
            opener,
            thread: None,
            call: None,
            read: 0,
            resting: false,
            working: false,
            calls: AcpCalls::default(),
            launches: Vec::new(),
            open: VecDeque::new(),
            tasks: HashSet::new(),
            told: "",
        }
    }
}

pub(super) struct Subagents {
    home: PathBuf,
    /// Where the CLI keeps its conversations.
    brain: Option<PathBuf>,
    known: Vec<Conversation>,
    threads: NativeSubagentMaterializer,
    streams: ChildConversationStreams,
}

fn is_conversation_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

fn protocol_kind(tool: &str) -> &'static str {
    match tool {
        "run_command" => "execute",
        "read_file" | "view_file" => "read",
        "edit_file" | "write_file" => "edit",
        "search_web" => "fetch",
        _ => "other",
    }
}

/// A step's result without the two lines of times above it.
fn result_of(step: &Value) -> &str {
    let mut said = step["content"].as_str().unwrap_or_default();
    for heading in ["Created At: ", "Completed At: "] {
        if said.starts_with(heading) {
            said = said.split_once('\n').map_or("", |(_, rest)| rest);
        }
    }
    said.trim()
}

/// What the opener wrote to a subagent.
fn message_of(step: &Value) -> Option<&str> {
    let (heading, message) = step["content"].as_str()?.split_once(" content=")?;
    heading.contains("[Message] ").then_some(())?;
    text_of(message.split("\n</SYSTEM_MESSAGE>").next()?)
}

/// The background command a step started.
fn started_task(step: &Value) -> Option<&str> {
    let said = (step["status"] == "RUNNING").then(|| step["content"].as_str())??;
    said.split_once("background task with task id: ")?
        .1
        .split_whitespace()
        .next()
}

/// The background command a system message says is over.
fn ended_task(message: &str) -> Option<&str> {
    let (task, rest) = message.strip_prefix("Task id \"")?.split_once('"')?;
    (rest.starts_with(" finished") || rest.starts_with(" was ")).then_some(task)
}

fn text_of(value: &str) -> Option<&str> {
    Some(value.trim()).filter(|value| !value.is_empty())
}

impl Subagents {
    pub fn new(turn: &AcpTurn<'_>, home: PathBuf) -> Self {
        Self {
            home,
            brain: None,
            known: Vec::new(),
            threads: NativeSubagentMaterializer::new(turn.thread_id, turn.turn_id),
            streams: ChildConversationStreams::new(turn.turn_id),
        }
    }

    /// The session is open. What its subagents did before belongs to earlier turns.
    pub fn open(&mut self, session: &str) {
        self.brain = crate::client_access::antigravity_brain_image_roots(&self.home)
            .pop()
            .filter(|_| is_conversation_id(session));
        self.known = vec![Conversation::new(session.to_string(), 0)];
        let mut at = 0;
        while at < self.known.len() {
            for id in self.started_by(at) {
                let mut old = Conversation::new(id, at);
                old.resting = true;
                old.read = self
                    .log(&old.id)
                    .map_or(0, |log| std::fs::metadata(log).map_or(0, |file| file.len()));
                self.known.push(old);
            }
            at += 1;
        }
    }

    fn log(&self, id: &str) -> Option<PathBuf> {
        let logs = self.brain.as_ref()?.join(id).join(".system_generated/logs");
        Some(logs.join("transcript_full.jsonl"))
    }

    /// The subagents of a conversation that are not known yet.
    fn started_by(&self, at: usize) -> Vec<String> {
        let Some(brain) = &self.brain else {
            return Vec::new();
        };
        let folder = brain
            .join(&self.known[at].id)
            .join(".system_generated/subagents");
        let files = std::fs::read_dir(folder).into_iter().flatten().flatten();
        let mut ids: Vec<String> = files
            .filter_map(|file| Some(file.file_name().to_str()?.strip_suffix(".json")?.into()))
            .filter(|id: &String| is_conversation_id(id))
            .filter(|id| self.known.iter().all(|known| known.id != *id))
            .collect();
        ids.sort();
        ids
    }

    fn role(&self, at: usize, id: &str) -> Option<String> {
        let file = self
            .brain
            .as_ref()?
            .join(&self.known[at].id)
            .join(".system_generated/subagents")
            .join(format!("{id}.json"));
        let about: Value = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
        text(&about["subagentDescriptor"]["role"]).map(str::to_string)
    }

    /// The whole steps a conversation gained.
    fn news(&mut self, at: usize) -> Vec<Value> {
        let Some(log) = self.log(&self.known[at].id) else {
            return Vec::new();
        };
        let from = self.known[at].read;
        let read = || {
            let mut file = std::fs::File::open(log)?;
            file.seek(SeekFrom::Start(from))?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            std::io::Result::Ok(bytes)
        };
        let mut bytes = read().unwrap_or_default();
        let whole = bytes.iter().rposition(|byte| *byte == b'\n');
        bytes.truncate(whole.map_or(0, |end| end + 1));
        self.known[at].read += bytes.len() as u64;
        bytes
            .split(|byte| *byte == b'\n')
            .filter_map(|line| serde_json::from_slice(line).ok())
            .collect()
    }

    /// Whether a call the protocol reports is a subagent's, whose thread shows it already.
    pub fn owns(&self, call: &str) -> bool {
        let Some((id, _)) = call.split_once(':') else {
            return false;
        };
        is_conversation_id(id) && self.log(id).is_some_and(|log| log.is_file())
    }

    /// The agent is starting a subagent with this call.
    pub fn launching(&mut self, update: &Value) {
        if self.brain.is_none() || self.known.is_empty() {
            return;
        }
        let call = update["toolCallId"].as_str().unwrap_or_default();
        if update["status"] == "failed" {
            self.known[0].launches.retain(|launch| launch.call != call);
        } else if !self
            .known
            .iter()
            .any(|known| known.call.as_deref() == Some(call))
        {
            self.known[0].launch(call, &update["rawInput"], false);
        }
    }

    /// The agent calls a subagent done once it has started: keeps that call open until it is.
    pub fn launched(&mut self, update: &mut Value) {
        if self.brain.is_none() || self.known.is_empty() || update["status"] != "completed" {
            return;
        }
        let call = update["toolCallId"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let mut children = self.known.iter();
        let child = children.find(|known| known.call.as_deref() == Some(call.as_str()));
        match child.map(|child| child.told) {
            Some("running") => {}
            Some(_) => return,
            None => self.known[0].launch(&call, &update["rawInput"], true),
        }
        update["status"] = json!("in_progress");
    }

    /// Shows what the subagents did since the last look. `calls` are those of the turn itself.
    pub fn look(&mut self, turn: &AcpTurn<'_>, emit_delta: &EmitDelta<'_>, calls: &mut AcpCalls) {
        if self.brain.is_none() {
            return;
        }
        let mut at = 0;
        while at < self.known.len() {
            for id in self.started_by(at) {
                self.known.push(Conversation::new(id, at));
            }
            if at > 0 {
                let steps = self.news(at);
                if !steps.is_empty() {
                    self.arrive(turn, calls, at, &steps);
                }
                for step in &steps {
                    self.show(turn, emit_delta, at, step);
                }
                if !steps.is_empty() {
                    let working = self.known[at].working;
                    let state = if working { "running" } else { "completed" };
                    self.settle(turn, calls, at, state);
                }
            }
            at += 1;
        }
        for at in 0..self.known.len() {
            let late = |launch: &Launch| launch.done.is_some_and(|at| at.elapsed() > ARRIVAL);
            while let Some(gone) = self.known[at].launches.iter().position(late) {
                let launch = self.known[at].launches.remove(gone);
                self.report(turn, calls, at, &launch.call, "completed", Map::new());
            }
        }
    }

    /// The turn is over, and with it every subagent.
    pub fn close(
        &mut self,
        turn: &AcpTurn<'_>,
        emit_delta: &EmitDelta<'_>,
        calls: &mut AcpCalls,
        finished: bool,
    ) {
        self.look(turn, emit_delta, calls);
        for at in 0..self.known.len() {
            let left = std::mem::take(&mut self.known[at].open);
            for (_, asked) in left {
                let call = asked["toolCallId"].as_str().unwrap_or_default();
                self.report(turn, calls, at, call, "completed", Map::new());
            }
            for launch in std::mem::take(&mut self.known[at].launches) {
                self.report(turn, calls, at, &launch.call, "completed", Map::new());
            }
            if self.known[at].working {
                self.settle(turn, calls, at, "stopped");
            }
        }
        self.streams.flush(
            turn.state,
            finished,
            &seal_segment_message,
            &emit_reasoning_activity,
            &emit_activity,
        );
    }

    /// Gives a conversation its thread and ties it to the call that started it.
    fn arrive(&mut self, turn: &AcpTurn<'_>, calls: &mut AcpCalls, at: usize, steps: &[Value]) {
        let conversation = &mut self.known[at];
        if conversation.thread.is_some() {
            return;
        }
        conversation.working = true;
        let (id, opener) = (conversation.id.clone(), conversation.opener);
        let fresh = !std::mem::take(&mut conversation.resting);
        let role = self.role(opener, &id);
        let brief = steps.iter().find_map(message_of).unwrap_or_default();
        let launches = &mut self.known[opener].launches;
        let same = |launch: &Launch| Some(launch.role.as_str()) == role.as_deref();
        let place = fresh
            .then(|| {
                let exact = launches
                    .iter()
                    .position(|launch| same(launch) && brief.contains(&launch.prompt));
                exact.or_else(|| launches.iter().position(same))
            })
            .flatten();
        let launch = place.map(|place| launches.remove(place));
        let identity = SubagentIdentity {
            nickname: role,
            prompt: launch.as_ref().map(|launch| launch.prompt.clone()),
            ..Default::default()
        };
        let opened_by = self.known[opener].thread.clone();
        let thread =
            self.threads
                .ensure_child(turn.state, &id, Some(&identity), opened_by.as_deref());
        self.known[at].thread = thread;
        self.known[at].call = launch.map(|launch| launch.call);
        self.settle(turn, calls, at, "running");
    }

    /// Shows how a subagent is doing, on its thread and on the opener's call.
    fn settle(&mut self, turn: &AcpTurn<'_>, calls: &mut AcpCalls, at: usize, state: &'static str) {
        let conversation = &mut self.known[at];
        if std::mem::replace(&mut conversation.told, state) == state {
            return;
        }
        if conversation.thread.is_some() {
            let id = &conversation.id;
            match state {
                "running" => self.threads.begin(turn.state, id, turn.turn_id),
                _ => self.threads.settle(turn.state, id, state, None),
            }
        }
        let Some(call) = conversation.call.clone() else {
            return;
        };
        let opener = conversation.opener;
        let mut about = Map::new();
        if conversation.thread.is_some() {
            let id = &conversation.id;
            about.insert("receiverThreadId".into(), json!(id));
            about.insert("agentStates".into(), json!({ id: { "status": state } }));
        }
        let status = if state == "running" {
            "in_progress"
        } else {
            "completed"
        };
        self.report(turn, calls, opener, &call, status, about);
    }

    /// Updates the row of a call in the conversation that made it.
    fn report(
        &mut self,
        turn: &AcpTurn<'_>,
        calls: &mut AcpCalls,
        at: usize,
        call: &str,
        status: &str,
        about: Map<String, Value>,
    ) {
        let update = json!({ "toolCallId": call, "status": status });
        let conversation = &mut self.known[at];
        let (calls, thread) = if at == 0 {
            (calls, Some(turn.thread_id))
        } else {
            (&mut conversation.calls, conversation.thread.as_deref())
        };
        calls.describe(call, about);
        let row = calls.on_update(&update, Instant::now());
        if let (Some(row), Some(thread)) = (row, thread) {
            emit_tool_row(turn.state, thread, turn.turn_id, row);
        }
    }

    fn show(&mut self, turn: &AcpTurn<'_>, emit_delta: &EmitDelta<'_>, at: usize, step: &Value) {
        let (state, turn_id) = (turn.state, turn.turn_id);
        let opener = self.known[self.known[at].opener].id.clone();
        let conversation = &mut self.known[at];
        let number = &step["step_index"];
        let thread = conversation.thread.clone();
        if step["source"] == "SYSTEM" {
            if let Some(message) = message_of(step) {
                conversation.working = true;
                // Word of its own command, not of its opener.
                if let Some(task) = ended_task(message) {
                    conversation.tasks.remove(task);
                    return;
                }
                if let Some(thread) = &thread {
                    let key = number.to_string();
                    self.threads.record_brief(state, thread, &key, message);
                }
            }
            return;
        }
        if step["type"] != "PLANNER_RESPONSE" {
            let Some((tool, mut update)) = conversation.open.pop_front() else {
                return;
            };
            if let Some(task) = started_task(step) {
                conversation.tasks.insert(task.to_string());
            }
            // Its report to the opener is the last thing the opener waits for.
            let reported = tool == "send_message" && update["rawInput"]["Recipient"] == opener;
            if reported {
                conversation.tasks.clear();
            }
            conversation.working = !(reported && conversation.open.is_empty());
            let failed = matches!(
                step["status"].as_str(),
                Some("ERROR" | "CANCELED" | "INVALID")
            );
            let started = tool == "invoke_subagent" && !failed;
            update["status"] = json!(match (failed, started) {
                (true, _) => "failed",
                (_, true) => "in_progress",
                _ => "completed",
            });
            let said = json!({ "type": "text", "text": result_of(step) });
            update["content"] = json!([{ "type": "content", "content": said }]);
            let call = update["toolCallId"].as_str().unwrap_or_default();
            if !started {
                conversation.launches.retain(|launch| launch.call != call);
            }
            // What it reported stands in its thread already.
            let row = (failed || tool != "send_message")
                .then(|| conversation.calls.on_update(&update, Instant::now()))
                .flatten();
            if let (Some(row), Some(thread)) = (row, &thread) {
                emit_tool_row(state, thread, turn_id, row);
            }
            return;
        }
        let asked = step["tool_calls"].as_array().cloned().unwrap_or_default();
        conversation.working = !asked.is_empty() || !conversation.tasks.is_empty();
        if let Some(thread) = &thread {
            let stream = self.streams.stream(thread);
            if let Some(thought) = text(&step["thinking"]) {
                stream.push_reasoning(state, turn_id, thought, &emit_reasoning_activity);
                stream.settle_reasoning(state, turn_id, &emit_reasoning_activity);
            }
            let reports = asked.iter().filter(|call| call["name"] == "send_message");
            let reports = reports.filter_map(|call| text(&call["args"]["Message"]));
            for said in text(&step["content"]).into_iter().chain(reports) {
                let seal = &seal_segment_message;
                stream.push_text(state, turn_id, None, said, &emit_delta, seal);
                stream.seal_text(state, turn_id, seal);
            }
        }
        for (place, asked) in asked.iter().enumerate() {
            let tool = asked["name"].as_str().unwrap_or("tool");
            let call = format!("{}:{number}:{place}", conversation.id);
            let mut input = asked["args"].clone();
            if tool == "invoke_subagent" {
                conversation.launch(&call, &input, true);
            }
            if input.is_object() {
                input["_toolName"] = json!(tool);
            }
            let title = text(&input["CommandLine"])
                .or_else(|| text(&input["toolSummary"]))
                .unwrap_or(tool);
            let mut update = json!({
                "sessionUpdate": "tool_call",
                "toolCallId": call,
                "status": "in_progress",
                "kind": protocol_kind(tool),
                "title": title,
                "rawInput": input,
            });
            if let Some(path) = text(&input["Path"]) {
                update["locations"] = json!([{ "path": path }]);
            }
            let row = (tool != "send_message")
                .then(|| conversation.calls.on_update(&update, Instant::now()))
                .flatten();
            if let (Some(row), Some(thread)) = (row, &thread) {
                emit_tool_row(state, thread, turn_id, row);
            }
            conversation.open.push_back((tool.to_string(), update));
        }
    }
}

impl Conversation {
    fn launch(&mut self, call: &str, input: &Value, done: bool) {
        let said = |key: &str| text(&input[key]).map(str::to_string);
        let place = self.launches.iter().position(|launch| launch.call == call);
        let place = place.unwrap_or_else(|| {
            self.launches.push(Launch {
                call: call.to_string(),
                role: String::new(),
                prompt: String::new(),
                done: None,
            });
            self.launches.len() - 1
        });
        let launch = &mut self.launches[place];
        if let Some(role) = said("Role") {
            launch.role = role;
        }
        if let Some(prompt) = said("Prompt") {
            launch.prompt = prompt;
        }
        if done && launch.done.is_none() {
            launch.done = Some(Instant::now());
        }
    }
}
