//! What OpenCode's own subagents say, think and do, each in a child thread of its own.

use std::{
    collections::{HashMap, HashSet},
    time::Instant,
};

use serde_json::{json, Value};

use super::{
    super::{
        acp::EmitDelta,
        emit_activity, emit_reasoning_activity, emit_tool_row,
        native_subagents::{
            ChildConversationStreams, NativeSubagentMaterializer, SubagentIdentity,
        },
        seal_segment_message,
    },
    text, OpenCodeTurn, Said,
};
use crate::tool_rows::OpenCodeCalls;

pub(super) struct Subagents {
    threads: NativeSubagentMaterializer,
    streams: ChildConversationStreams,
    calls: HashMap<String, OpenCodeCalls>,
    said: HashMap<String, Said>,
    /// Which messages are the subagent's own, and the parts that came before that was known.
    roles: HashMap<String, bool>,
    early: HashMap<String, Vec<Value>>,
    /// The calls that left their subagent working in the background, by its session.
    background: HashMap<String, Value>,
    /// Sessions the user stopped, until they say they ended.
    stopped: HashSet<String>,
}

impl Subagents {
    pub fn new(turn: &OpenCodeTurn<'_>) -> Self {
        Self {
            threads: NativeSubagentMaterializer::new(turn.thread_id, turn.turn_id),
            streams: ChildConversationStreams::new(turn.turn_id),
            calls: HashMap::new(),
            said: HashMap::new(),
            roles: HashMap::new(),
            early: HashMap::new(),
            background: HashMap::new(),
            stopped: HashSet::new(),
        }
    }

    /// The user stops this subagent, or the stop was refused.
    pub fn stop(&mut self, session: &str, stops: bool) {
        if stops {
            self.stopped.insert(session.to_string());
        } else {
            self.stopped.remove(session);
        }
    }

    /// A tool part names the subagent it started. `opener` is the subagent that called it.
    pub fn started(
        &mut self,
        turn: &OpenCodeTurn<'_>,
        session: &str,
        opener: Option<&str>,
        part: &Value,
    ) {
        let state = &part["state"];
        let ended = text(&state["metadata"]["ended"]);
        let in_background = state["metadata"]["background"] == true && ended.is_none();
        if in_background {
            self.background.insert(session.to_string(), part.clone());
        }
        let input = &state["input"];
        let of = |key: &str| text(&input[key]).map(str::to_string);
        let identity = SubagentIdentity {
            nickname: of("description"),
            role: of("subagent_type"),
            prompt: of("prompt"),
            ..Default::default()
        };
        let opener = opener.map(|opener| self.threads.child_thread_id(opener));
        let thread =
            self.threads
                .ensure_child(turn.state, session, Some(&identity), opener.as_deref());
        if let (Some(thread), Some(prompt), Some(call)) =
            (thread, identity.prompt, text(&part["callID"]))
        {
            self.threads
                .record_brief(turn.state, &thread, call, &prompt);
        }
        let threads = &mut self.threads;
        let ends = ended.is_some()
            || matches!(text(&state["status"]), Some("completed" | "error")) && !in_background;
        if ends && self.stopped.remove(session) {
            return threads.settle(turn.state, session, "stopped", None);
        }
        match (text(&state["status"]), ended) {
            (_, Some(ended)) => threads.settle(turn.state, session, ended, None),
            (Some("completed"), None) if !in_background => {
                threads.settle(turn.state, session, "completed", None);
            }
            (Some("error"), None) => {
                threads.settle(turn.state, session, "failed", text(&state["error"]));
            }
            _ => threads.begin(turn.state, session, turn.turn_id),
        }
    }

    /// The call of a subagent that worked in the background, now that it ended.
    pub fn ended(&mut self, session: &str, state: &str) -> Option<Value> {
        let mut part = self.background.remove(session)?;
        part["state"]["metadata"]["ended"] = json!(state);
        Some(part)
    }

    pub fn tool(&mut self, turn: &OpenCodeTurn<'_>, session: &str, part: &Value) {
        let Some(thread) = self.thread(turn, session) else {
            return;
        };
        let stream = self.streams.stream(&thread);
        stream.settle_reasoning(turn.state, turn.turn_id, &emit_reasoning_activity);
        stream.mark_break();
        let calls = self.calls.entry(session.to_string()).or_default();
        if let Some(row) = calls.on_part(part, Instant::now()) {
            emit_tool_row(turn.state, &thread, turn.turn_id, row);
        }
    }

    /// Takes in any other event of a subagent's session.
    pub fn hear(
        &mut self,
        turn: &OpenCodeTurn<'_>,
        emit_delta: &EmitDelta<'_>,
        session: &str,
        kind: &str,
        props: &Value,
    ) {
        match kind {
            "message.part.updated" => {
                let part = &props["part"];
                let Some(id) = text(&part["id"]) else { return };
                let thinks = part["type"] == "reasoning";
                if !(thinks || part["type"] == "text")
                    || part["synthetic"] == true
                    || part["ignored"] == true
                {
                    return;
                }
                let message = part["messageID"].as_str().unwrap_or_default();
                match self.roles.get(message) {
                    Some(true) => {}
                    Some(false) => return,
                    None => {
                        let early = self.early.entry(message.to_string()).or_default();
                        return early.push(props.clone());
                    }
                }
                let known = self.said.entry(id.to_string()).or_insert_with(|| Said {
                    message: message.to_string(),
                    thinks,
                    text: String::new(),
                });
                let whole = part["text"].as_str().unwrap_or_default();
                let new = whole.strip_prefix(known.text.as_str()).unwrap_or_default();
                let new = new.to_string();
                self.say(turn, emit_delta, session, id, &new);
            }
            "message.part.delta" if props["field"] == "text" => {
                let id = props["partID"].as_str().unwrap_or_default();
                let new = props["delta"].as_str().unwrap_or_default();
                self.say(turn, emit_delta, session, id, new);
            }
            "message.updated" => {
                let info = &props["info"];
                let Some(id) = text(&info["id"]) else { return };
                self.roles
                    .insert(id.to_string(), info["role"] == "assistant");
                for early in self.early.remove(id).unwrap_or_default() {
                    self.hear(turn, emit_delta, session, "message.part.updated", &early);
                }
                if text(&info["finish"]).is_none() {
                    return;
                }
                if let Some(thread) = self.thread(turn, session) {
                    let stream = self.streams.stream(&thread);
                    stream.settle_reasoning(turn.state, turn.turn_id, &emit_reasoning_activity);
                    stream.seal_text(turn.state, turn.turn_id, &seal_segment_message);
                }
            }
            _ => {}
        }
    }

    fn say(
        &mut self,
        turn: &OpenCodeTurn<'_>,
        emit_delta: &EmitDelta<'_>,
        session: &str,
        id: &str,
        new: &str,
    ) {
        let Some(part) = self.said.get_mut(id).filter(|_| !new.is_empty()) else {
            return;
        };
        part.text.push_str(new);
        let thinks = part.thinks;
        let Some(thread) = self.thread(turn, session) else {
            return;
        };
        let (state, turn_id) = (turn.state, turn.turn_id);
        let stream = self.streams.stream(&thread);
        if thinks {
            stream.push_reasoning(state, turn_id, new, &emit_reasoning_activity);
            return;
        }
        stream.settle_reasoning(state, turn_id, &emit_reasoning_activity);
        let seal = &seal_segment_message;
        stream.push_text(state, turn_id, Some(id), new, &emit_delta, seal);
    }

    fn thread(&mut self, turn: &OpenCodeTurn<'_>, session: &str) -> Option<String> {
        self.threads.ensure_child(turn.state, session, None, None)
    }

    /// The turn is over, and with it every subagent.
    pub fn close(&mut self, turn: &OpenCodeTurn<'_>, finished: bool) {
        self.streams.flush(
            turn.state,
            finished,
            &seal_segment_message,
            &emit_reasoning_activity,
            &emit_activity,
        );
        let status = if finished { "completed" } else { "stopped" };
        self.threads.settle_all(turn.state, status);
    }
}
