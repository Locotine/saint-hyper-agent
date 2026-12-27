//! Stops or moves to the background one task of a running turn (TypeScript `stopTask`,
//! `backgroundTask` and the targeted `interruptTurn` of the provider adapters).

use std::{collections::HashMap, sync::Arc};

use serde_json::{json, Value};
use tokio::sync::oneshot;
use uuid::Uuid;

use super::{emit_activity, emit_domain_event, record_command_receipt};
use crate::{claude_notices::ClaudeNotices, rpc::RpcError, AppState};

/// What the provider answered, or why it refused.
pub(crate) type Outcome = Result<Value, String>;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum TaskCommand {
    /// Ends the task with this provider id.
    Stop(String),
    /// Lets the turn go on while the tool call with this id still works.
    Background(String),
    /// Ends the subagent with this provider thread id.
    StopAgent(String),
    /// Asks a Claude process this control request.
    Ask(Value),
}

pub(crate) struct TaskRequest {
    pub command: TaskCommand,
    /// Dropped without an answer when the turn ends first: then nothing is left to stop.
    pub reply: oneshot::Sender<Outcome>,
}

/// Handles `thread.task.stop` and `thread.task.background`.
pub(super) async fn dispatch(
    state: &Arc<AppState>,
    payload: &Value,
    command_id: Option<&str>,
    now: &str,
) -> Result<Value, RpcError> {
    let field = |name: &str| {
        let value = payload[name].as_str().map(str::trim);
        let value = value.filter(|value| !value.is_empty());
        value.ok_or_else(|| RpcError::new(format!("Missing {name}.")))
    };
    let thread = field("threadId")?;
    let stops = payload["type"] == "thread.task.stop";
    let (key, event) = if stops {
        ("taskId", "thread.task-stop-requested")
    } else {
        ("toolUseId", "thread.task-background-requested")
    };
    let id = field(key)?.to_string();
    let requested = json!({ "threadId": thread, key: id, "createdAt": now });
    let sequence = emit_domain_event(state, "thread", thread, event, command_id, requested);
    record_command_receipt(state, command_id, "thread", thread, sequence);
    let (command, kind, summary) = if stops {
        (
            TaskCommand::Stop(id),
            "provider.task.stop.failed",
            "Provider task stop failed",
        )
    } else {
        (
            TaskCommand::Background(id),
            "provider.task.background.failed",
            "Provider task background failed",
        )
    };
    let owner = owner_of(state, thread).map_or(thread.to_string(), |(owner, _)| owner);
    if !send(state, &owner, thread, command, kind, summary).await {
        let detail = "No active provider session is bound to this thread.";
        emit_activity(
            state,
            thread,
            "",
            "error",
            kind,
            summary,
            json!({ "detail": detail }),
        );
    }
    Ok(json!({ "sequence": sequence }))
}

/// Asks the agent that runs the subagent `thread` to end it. False when `thread` is not a
/// subagent of a running agent.
pub(super) async fn stop_subagent(state: &Arc<AppState>, thread: &str) -> bool {
    let Some((owner, agent)) = owner_of(state, thread) else {
        return false;
    };
    let (kind, summary) = (
        "provider.turn.interrupt.failed",
        "Provider turn interrupt failed",
    );
    let command = TaskCommand::StopAgent(agent);
    send(state, &owner, thread, command, kind, summary).await
}

/// Whether `thread` is a subagent at work in a turn of its parent.
pub(super) fn runs_for_its_parent(state: &AppState, thread: &str) -> bool {
    let Some((owner, _)) = owner_of(state, thread) else {
        return false;
    };
    let db = state.db.as_ref().and_then(|db| db.lock().ok());
    let row = db.and_then(|db| db.get_thread_shell_json(thread).ok().flatten());
    state.turn_runtime.is_occupied(&owner)
        && row.is_some_and(|row| row["session"]["status"] == "running")
}

/// The thread whose turn runs the subagent `thread`, and the id its provider knows it by.
fn owner_of(state: &AppState, thread: &str) -> Option<(String, String)> {
    let db = state.db.as_ref()?.lock().ok()?;
    let row = db.get_thread_shell_json(thread).ok()??;
    let owner = row["parentThreadId"].as_str()?;
    let agent = thread.strip_prefix(&format!("subagent:{owner}:"))?;
    Some((owner.to_string(), agent.to_string()))
}

/// Hands a command to the thread's turn, or to the Claude process that waits for the next one.
pub(super) async fn control(
    state: &AppState,
    thread: &str,
    command: TaskCommand,
) -> Option<oneshot::Receiver<Outcome>> {
    let runtime = &state.turn_runtime;
    let turn = runtime.control_task(thread, command.clone()).await;
    if turn.is_some() {
        return turn;
    }
    // Without a background task there is nothing to stop.
    let takes = matches!(command, TaskCommand::Ask(_)) || runtime.works_in_background(thread);
    takes.then(|| state.claude_processes.control(thread, command))?
}

/// False when nothing of `owner` takes the command. A refusal is shown on `thread`.
async fn send(
    state: &Arc<AppState>,
    owner: &str,
    thread: &str,
    command: TaskCommand,
    kind: &'static str,
    summary: &'static str,
) -> bool {
    let Some(answer) = control(state, owner, command).await else {
        return false;
    };
    let (state, thread) = (state.clone(), thread.to_string());
    tokio::spawn(async move {
        if let Ok(Err(detail)) = answer.await {
            let payload = json!({ "detail": detail });
            emit_activity(&state, &thread, "", "error", kind, summary, payload);
        }
    });
    true
}

/// The task commands a Claude process has not answered yet.
#[derive(Default)]
pub(super) struct ClaudeTasks {
    sent: HashMap<String, oneshot::Sender<Outcome>>,
    /// Subagents to stop as soon as Claude names their task.
    waiting: HashMap<String, oneshot::Sender<Outcome>>,
}

impl ClaudeTasks {
    /// The control request for a command. `call` is the call a subagent runs under now, and
    /// `launching` tells whether a call still waits for its result.
    pub fn request(
        &mut self,
        request: TaskRequest,
        notices: &ClaudeNotices,
        call: impl Fn(&str) -> String,
        launching: impl Fn(&str) -> bool,
    ) -> Option<String> {
        let control = match request.command {
            TaskCommand::Stop(task) => json!({ "subtype": "stop_task", "task_id": task }),
            TaskCommand::Background(id) => {
                json!({ "subtype": "background_tasks", "tool_use_id": call(&id) })
            }
            TaskCommand::Ask(request) => request,
            TaskCommand::StopAgent(id) => match notices.task_of(&id) {
                Some(task) => json!({ "subtype": "stop_task", "task_id": task }),
                None => {
                    if launching(&id) {
                        self.waiting.insert(id, request.reply);
                    }
                    return None;
                }
            },
        };
        Some(self.send(control, request.reply))
    }

    fn send(&mut self, control: Value, reply: oneshot::Sender<Outcome>) -> String {
        let id = format!("saint-task-{}", Uuid::new_v4());
        let frame = json!({ "type": "control_request", "request_id": id, "request": control });
        self.sent.insert(id, reply);
        format!("{frame}\n")
    }

    /// The command did not reach Claude.
    pub fn undelivered(&mut self, frame: &str) {
        let frame: Value = serde_json::from_str(frame).unwrap_or_default();
        let reply = frame["request_id"].as_str().map(|id| self.sent.remove(id));
        if let Some(Some(reply)) = reply {
            let _ = reply.send(Err("Claude no longer takes commands.".into()));
        }
    }

    /// Takes a line of Claude in, with the calls of its subagents already named. Returns a stop
    /// that waited for this line.
    pub fn on_line(&mut self, line: &Value) -> Option<String> {
        if line["type"] == "control_response" {
            let response = &line["response"];
            let reply = self.sent.remove(response["request_id"].as_str()?)?;
            let _ = reply.send(if response["subtype"] == "success" {
                Ok(response["response"].clone())
            } else {
                let error = response["error"].as_str();
                Err(error.unwrap_or("Claude refused the request.").to_string())
            });
            return None;
        }
        let id = line["tool_use_id"].as_str()?;
        match line["subtype"].as_str()? {
            "task_started" => {
                let reply = self.waiting.remove(id)?;
                let control = json!({ "subtype": "stop_task", "task_id": line["task_id"] });
                Some(self.send(control, reply))
            }
            "task_notification" => {
                self.waiting.remove(id);
                None
            }
            _ => None,
        }
    }
}

/// The turns of a Codex process's subagents, and the stops it has not answered yet.
#[derive(Default)]
pub(crate) struct CodexTasks {
    turns: HashMap<String, String>,
    sent: HashMap<u64, oneshot::Sender<Outcome>>,
}

impl CodexTasks {
    pub fn on_notification(&mut self, provider_thread: &str, method: &str, params: &Value) {
        if matches!(method, "turn/completed" | "turn/aborted") {
            self.turns.remove(provider_thread);
            return;
        }
        let turn = params["turn"]["id"].as_str().or(params["turnId"].as_str());
        if let Some(turn) = turn {
            self.turns
                .insert(provider_thread.to_string(), turn.to_string());
        }
    }

    /// The JSON-RPC request `id` for a command.
    pub fn request(&mut self, id: u64, request: TaskRequest) -> Option<Value> {
        let refused = match request.command {
            TaskCommand::StopAgent(agent) => {
                let Some(turn) = self.turns.get(&agent) else {
                    // It is between two turns or done.
                    let _ = request.reply.send(Ok(Value::Null));
                    return None;
                };
                self.sent.insert(id, request.reply);
                return Some(json!({
                    "jsonrpc": "2.0", "id": id, "method": "turn/interrupt",
                    "params": { "threadId": agent, "turnId": turn },
                }));
            }
            TaskCommand::Stop(_) => "stopping",
            TaskCommand::Background(_) => "backgrounding",
            TaskCommand::Ask(_) => "inspecting",
        };
        let detail = format!("Provider 'codex' does not support {refused} a provider task.");
        let _ = request.reply.send(Err(detail));
        None
    }

    /// True when the refused request was a stop of this turn.
    pub fn on_refusal(&mut self, id: Option<u64>, error: &str) -> bool {
        let Some(reply) = id.and_then(|id| self.sent.remove(&id)) else {
            return false;
        };
        let _ = reply.send(Err(error.to_string()));
        true
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::{
        claude_live::tests::{provider_fixture, Fixture, THREAD},
        dispatch_command, now_iso,
    };
    use super::*;

    /// Launches a background agent, answers, and speaks up when the agent was stopped.
    const FAKE_CLAUDE: &str = r#"#!/usr/bin/env python3
import json, sys
log = open(__file__ + ".log", "a")
def out(value): print(json.dumps(value), flush=True)
def system(subtype, **fields): out({"type": "system", "subtype": subtype, **fields})
def say(text):
    out({"type": "assistant", "message": {"id": text, "content": [{"type": "text", "text": text}]}})
    out({"type": "result", "subtype": "success", "is_error": False, "result": text})
for line in sys.stdin:
    msg = json.loads(line)
    if msg["type"] == "user":
        system("init")
        out({"type": "assistant", "message": {"id": "a", "content": [{"type": "tool_use", "id": "tu", "name": "Agent", "input": {"prompt": "go", "description": "d", "run_in_background": True}}]}})
        system("background_tasks_changed", tasks=[{"task_id": "k1", "task_type": "local_agent"}])
        system("task_started", task_id="k1", tool_use_id="tu", task_type="local_agent", subagent_type="general-purpose", is_backgrounded=True, description="d")
        out({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "tu", "content": "launched"}]}})
        say("launched")
        continue
    request = msg["request"]
    log.write(json.dumps(["control", 0, request]) + "\n"); log.flush()
    answer = {"subtype": "success", "request_id": msg["request_id"], "response": {}}
    if request.get("task_id") == "bad" or request["subtype"] == "background_tasks":
        answer = {"subtype": "error", "request_id": msg["request_id"], "error": "not this one"}
    elif request["subtype"] == "stop_task":
        system("task_notification", task_id="k1", tool_use_id="tu", status="stopped")
        system("background_tasks_changed", tasks=[])
    out({"type": "control_response", "response": answer})
    if request["subtype"] == "stop_task" and answer["subtype"] == "success":
        system("init")
        say("the agent was stopped")
"#;

    const FAKE_CODEX: &str = r#"#!/usr/bin/env python3
import json, sys
log = open(__file__ + ".log", "a")
def out(value): print(json.dumps({"jsonrpc": "2.0", **value}), flush=True)
for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get("method")
    if method == "thread/start":
        out({"id": msg["id"], "result": {"thread": {"id": "root"}}})
    elif method == "turn/start":
        out({"id": msg["id"], "result": {"turn": {"id": "root-turn"}}})
        out({"method": "item/completed", "params": {"threadId": "root", "turnId": "root-turn", "item": {"type": "collabAgentToolCall", "id": "c1", "tool": "spawnAgent", "status": "completed", "senderThreadId": "root", "receiverThreadIds": ["kid"], "prompt": "go"}}})
        out({"method": "turn/started", "params": {"threadId": "kid", "turn": {"id": "kid-turn"}}})
        out({"method": "item/agentMessage/delta", "params": {"threadId": "kid", "turnId": "kid-turn", "itemId": "k", "delta": "working"}})
    elif method == "turn/interrupt":
        log.write(json.dumps(["interrupt", 0, msg["params"]]) + "\n"); log.flush()
        out({"id": msg["id"], "result": {}})
        out({"method": "turn/completed", "params": {"threadId": "kid", "turn": {"id": "kid-turn", "status": "interrupted"}}})
        out({"method": "turn/completed", "params": {"threadId": "root", "turn": {"id": "root-turn", "status": "completed"}}})
    elif "id" in msg and method:
        out({"id": msg["id"], "result": {}})
"#;

    async fn command(f: &Fixture, fields: Value) {
        let mut command =
            json!({ "commandId": Uuid::new_v4().to_string(), "createdAt": now_iso() });
        let fields = fields.as_object().unwrap().clone();
        command.as_object_mut().unwrap().extend(fields);
        dispatch_command(f.state.clone(), command).await.unwrap();
    }

    fn completed(f: &Fixture) -> Vec<Value> {
        f.payloads("turn.completed")
    }

    #[tokio::test]
    async fn a_background_agent_can_be_stopped_after_the_answer() {
        let f = provider_fixture(
            "claudeAgent",
            "claude-sonnet-5-5",
            FAKE_CLAUDE,
            "full-access",
        );
        f.send("go", json!({})).await;
        // The turn is over; the agent works on.
        f.wait("the answer", |f| completed(f).len() == 1).await;
        f.wait("the agent", |f| {
            f.state.turn_runtime.works_in_background(THREAD)
        })
        .await;
        let kid = format!("subagent:{THREAD}:tu");
        command(
            &f,
            json!({ "type": "thread.task.stop", "threadId": THREAD, "taskId": "bad" }),
        )
        .await;
        command(
            &f,
            json!({ "type": "thread.task.background", "threadId": THREAD, "toolUseId": "tu" }),
        )
        .await;
        f.wait("refusals", |f| {
            f.payloads("provider.task.background.failed").len() == 1
                && f.payloads("provider.task.stop.failed") == [json!({ "detail": "not this one" })]
        })
        .await;
        command(
            &f,
            json!({ "type": "thread.turn.interrupt", "threadId": kid }),
        )
        .await;
        // Claude reports it in a turn of its own.
        f.wait("the report", |f| completed(f).len() == 2).await;
        assert_eq!(completed(&f)[1]["state"], "completed");
        let stop = json!({ "subtype": "stop_task", "task_id": "k1" });
        assert!(f.log("control").iter().any(|(_, sent)| *sent == stop));
        {
            let db = f.state.db.as_ref().unwrap().lock().unwrap();
            let messages = db.list_thread_messages_json(THREAD).unwrap();
            assert!(messages
                .iter()
                .any(|m| m["text"] == "the agent was stopped"));
        }
        command(
            &f,
            json!({ "type": "thread.task.stop", "threadId": THREAD, "taskId": "k1" }),
        )
        .await;
        assert_eq!(f.payloads("provider.task.stop.failed").len(), 2);
    }

    #[tokio::test]
    async fn stopping_a_codex_subagent_leaves_the_turn_running() {
        let f = provider_fixture("codex", "gpt-5.4", FAKE_CODEX, "full-access");
        f.send("go", json!({})).await;
        let kid = format!("subagent:{THREAD}:kid");
        let exists = |f: &Fixture| {
            let db = f.state.db.as_ref().unwrap().lock().unwrap();
            let messages = db.list_thread_messages_json(&kid).unwrap();
            messages.iter().any(|m| m["text"] == "working")
        };
        f.wait("subagent", exists).await;
        command(
            &f,
            json!({ "type": "thread.turn.interrupt", "threadId": kid }),
        )
        .await;
        f.wait("end", |f| !completed(f).is_empty()).await;
        assert_eq!(completed(&f)[0]["state"], "completed");
        assert_eq!(
            f.log("interrupt"),
            [(0, json!({ "threadId": "kid", "turnId": "kid-turn" }))]
        );
    }
}
