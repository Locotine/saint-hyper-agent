//! What Claude reports next to its conversation: background tasks, compaction, retries, hooks
//! and account state (TypeScript `handleSystemMessage` and `handleSdkTelemetryMessage` in
//! `ClaudeAdapter.ts`, with the activities `providerRuntimeActivityProjection.ts` made of them).

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};

use serde_json::{json, Value};

use crate::claude_workflows::{self, Launch, Workflows};
use crate::tool_rows::{bounded_data, cut, MAX_DETAIL_CHARS, MAX_STRING_CHARS};

/// An activity Claude's notice becomes.
#[derive(Debug, PartialEq)]
pub(crate) struct Notice {
    /// The child thread it belongs to; `None` is the main conversation.
    pub child: Option<String>,
    /// A fixed id for a row that later notices replace.
    pub id: Option<String>,
    pub tone: &'static str,
    pub kind: &'static str,
    pub summary: String,
    pub payload: Value,
}

/// Who made a tool call.
pub(crate) enum Caller {
    Main,
    Child(String),
}

/// Finds the open tool call with an id, or the one that launched work with a description.
pub(crate) trait OpenCalls {
    fn by_id(&self, tool_use_id: &str) -> Option<Caller>;
    fn by_description(&self, description: &str) -> Option<Caller>;
    fn input(&self, tool_use_id: &str) -> Option<&Value>;
}

struct Task {
    child: Option<String>,
    tool_use_id: Option<String>,
    subagent: bool,
    title: Option<String>,
    /// Ends with the turn.
    foreground: bool,
}

/// The tasks and the compaction of one turn.
#[derive(Default)]
pub(crate) struct ClaudeNotices {
    tasks: HashMap<String, Task>,
    background: HashSet<String>,
    compacting: bool,
    workflows: Workflows,
}

fn text(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn row(
    tone: &'static str,
    kind: &'static str,
    summary: impl Into<String>,
    payload: Value,
) -> Notice {
    Notice {
        child: None,
        id: None,
        tone,
        kind,
        summary: summary.into(),
        payload,
    }
}

/// Whether the shell did not find the command of a failed hook.
fn hook_is_missing(line: &Value) -> bool {
    // The answers of a POSIX shell and of cmd.exe.
    matches!(line["exit_code"].as_i64(), Some(127 | 9009))
}

/// Says once per session that a hook's command is gone. It fails on every event it is set for,
/// which can be each tool call, and does no harm beyond that.
fn missing_hook(line: &Value, message: Option<&str>) -> Option<Notice> {
    static TOLD: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);
    let message = message.unwrap_or("The shell did not find the command.");
    let first = TOLD.lock().ok()?.insert(json!([line["session_id"], message]).to_string());
    if !first {
        return None;
    }
    let message = format!(
        "{}\nA hook in Claude's settings runs a command that no longer exists. Your chat is not \
         affected. Remove the hook from settings.json, or install the app that added it again.",
        cut(message, 500, "...")
    );
    let payload = json!({
        "message": message, "detail": message, "hookId": line["hook_id"],
        "outcome": line["outcome"],
    });
    Some(row("info", "runtime.warning", "Hook command not found", payload))
}

/// An object of the fields that have a value.
fn fields<const N: usize>(entries: [(&str, Value); N]) -> Value {
    let kept = entries.into_iter().filter(|(_, value)| !value.is_null());
    Value::Object(kept.map(|(key, value)| (key.to_string(), value)).collect())
}

fn warning(message: &str, summary: Option<&str>, native: &str, line: &Value) -> Notice {
    let message = cut(message, MAX_STRING_CHARS, "...");
    let data = crate::thread_diagnostics::sanitize_diagnostic_value(line);
    let payload = json!({
        "message": message, "detail": message, "nativeEventType": native,
        "data": bounded_data(&data),
    });
    row(
        "info",
        "runtime.warning",
        summary.unwrap_or(&message),
        payload,
    )
}

fn compaction(summary: &str, status: &str) -> Notice {
    let tone = if status == "failed" { "error" } else { "info" };
    let payload = json!({ "itemType": "context_compaction", "status": status });
    row(tone, "context-compaction", summary, payload)
}

/// The conversation was compacted, by a command or before this turn.
pub(crate) fn compacted(payload: Value) -> Notice {
    row(
        "info",
        "context-compaction",
        "Context compacted manually",
        payload,
    )
}

impl ClaudeNotices {
    /// Takes a `system`, `tool_progress`, `tool_use_summary`, `auth_status` or
    /// `rate_limit_event` line in.
    pub fn on_line(&mut self, line: &Value, calls: &impl OpenCalls) -> Option<Notice> {
        match line["type"].as_str()? {
            "system" => self.on_system(line, calls),
            "tool_progress" => self.on_tool_progress(line, calls),
            "tool_use_summary" => {
                let detail = cut(text(&line["summary"])?, 8_000, "...");
                let before = &line["preceding_tool_use_ids"];
                let last = before.as_array().and_then(|ids| ids.last()?.as_str());
                let mut payload = json!({ "detail": detail });
                if last.is_some() {
                    payload["data"] = json!({ "precedingToolUseIds": before });
                }
                let mut notice = row("info", "tool.summary", "Tool summary", payload);
                notice.id = last.map(|id| format!("provider-tool-summary:{id}"));
                Some(notice)
            }
            // What a login prints can hold credentials, so only its state is shown.
            "auth_status" => Some(if text(&line["error"]).is_some() {
                let detail = "Check your Claude account in Settings.";
                row(
                    "error",
                    "auth.status",
                    "Claude authentication needs attention.",
                    json!({ "provider": "claudeAgent", "detail": detail }),
                )
            } else {
                let summary = if line["isAuthenticating"].as_bool()? {
                    "Claude authentication started"
                } else {
                    "Claude authentication finished"
                };
                let payload = json!({ "provider": "claudeAgent" });
                row("info", "auth.status", summary, payload)
            }),
            "rate_limit_event" => {
                let mut payload = line.as_object()?.clone();
                payload.insert("provider".into(), json!("claudeAgent"));
                let (kind, summary) = ("account.rate-limits.updated", "Rate limits updated");
                Some(row(
                    "info",
                    kind,
                    summary,
                    bounded_data(&Value::Object(payload)),
                ))
            }
            _ => None,
        }
    }

    fn on_system(&mut self, line: &Value, calls: &impl OpenCalls) -> Option<Notice> {
        match line["subtype"].as_str()? {
            "api_retry" => {
                let delay = (line["retry_delay_ms"].as_f64().unwrap_or(0.0) / 1000.0).ceil();
                let reason = line["error_status"]
                    .as_u64()
                    .map_or("connection error".into(), |status| format!("HTTP {status}"));
                let (attempt, most) = (&line["attempt"], &line["max_retries"]);
                let message = format!("Request retry {attempt}/{most} in {delay}s ({reason}).");
                Some(warning(&message, None, "api_retry", line))
            }
            "permission_denied" => {
                let reason = text(&line["decision_reason"])
                    .or_else(|| text(&line["message"]))
                    .unwrap_or("Claude's automatic permission reviewer denied this action.");
                let tool = line["tool_name"].as_str().unwrap_or("A tool");
                let message = format!("{tool} was denied: {reason}");
                Some(warning(&message, Some("Runtime warning"), "system", line))
            }
            "status" if line["status"] == "compacting" && !self.compacting => {
                self.compacting = true;
                Some(compaction("Compacting context", "inProgress"))
            }
            "compact_boundary" => {
                self.compacting = false;
                let payload = json!({ "state": "compacted", "detail": bounded_data(line) });
                Some(compacted(payload))
            }
            "model_refusal_fallback" => {
                let field = |snake: &str, camel: &str| {
                    text(&line[snake])
                        .or_else(|| text(&line[camel]))
                        .map(str::to_string)
                };
                let from = field("original_model", "originalModel")?;
                let to = field("fallback_model", "fallbackModel")?;
                let reason =
                    text(&line["content"]).unwrap_or("Model safeguards rerouted this request.");
                Some(row(
                    "info",
                    "model.rerouted",
                    format!("Model switched: {from} -> {to}"),
                    json!({ "fromModel": from, "toModel": to, "detail": cut(reason, 500, "...") }),
                ))
            }
            "hook_response" => {
                let outcome = line["outcome"].as_str()?;
                if matches!(outcome, "success" | "cancelled") {
                    return None;
                }
                let message = ["stderr", "output", "stdout"]
                    .iter()
                    .find_map(|key| text(&line[*key]));
                if hook_is_missing(line) {
                    return missing_hook(line, message);
                }
                let summary = "Lifecycle hook failed";
                let message = cut(message.unwrap_or(summary), 500, "...");
                let payload = json!({
                    "message": message, "detail": message, "hookId": line["hook_id"],
                    "outcome": outcome,
                });
                let tone = if outcome == "error" { "error" } else { "info" };
                Some(row(tone, "runtime.warning", summary, payload))
            }
            "task_started" => self.on_task_started(line, calls),
            "task_progress" => {
                let id = line["task_id"].as_str()?;
                let task = self.tasks.get(id)?;
                let description = text(&line["description"]).unwrap_or("Task");
                self.workflows.progress(id, description);
                let short = |value: &str| json!(cut(value, MAX_DETAIL_CHARS, "..."));
                let summary = text(&line["summary"]);
                let run = task.subagent.then_some(task);
                let payload = fields([
                    ("taskId", line["task_id"].clone()),
                    ("toolUseId", json!(run.and_then(|t| t.tool_use_id.clone()))),
                    (
                        "subagentTitle",
                        json!(run.and_then(|t| t.title.as_deref()).map(short)),
                    ),
                    ("detail", short(summary.unwrap_or(description))),
                    ("description", short(description)),
                    ("summary", json!(summary.map(short))),
                    ("lastToolName", json!(text(&line["last_tool_name"]))),
                    ("usage", line["usage"].clone()),
                    ("workflowTaskId", json!(self.workflows.workflow_of(id))),
                ]);
                let title = if payload["toolUseId"].is_null() {
                    "Reasoning update"
                } else {
                    "Subagent progress"
                };
                let mut notice = row("info", "task.progress", title, payload);
                notice.child.clone_from(&task.child);
                Some(notice)
            }
            "task_updated" => self.on_task_updated(line),
            "task_notification" => {
                let id = line["task_id"].as_str()?;
                self.background.remove(id);
                let task = self.tasks.remove(id)?;
                let detail = text(&line["summary"]).map(|t| cut(t, MAX_STRING_CHARS, "..."));
                let status = line["status"].as_str().unwrap_or("completed");
                let workflow = self.workflows.workflow_of(id).cloned();
                let agents = self.workflows.finished(line);
                let mut notice = task_completed(id, &task, status, detail, &line["usage"]);
                if let Some(workflow) = workflow {
                    notice.payload["workflowTaskId"] = json!(workflow);
                }
                if let Some(agents) = agents {
                    notice.payload["workflowAgents"] = json!(agents);
                }
                Some(notice)
            }
            "background_tasks_changed" => self.on_background(line, calls),
            _ => None,
        }
    }

    fn on_task_started(&mut self, line: &Value, calls: &impl OpenCalls) -> Option<Notice> {
        let id = line["task_id"].as_str()?;
        let tool_use_id = line["tool_use_id"].as_str();
        let child = match tool_use_id.and_then(|id| calls.by_id(id)) {
            Some(Caller::Child(child)) => Some(child),
            _ => None,
        };
        let description = text(&line["description"]).map(|t| cut(t, MAX_DETAIL_CHARS, "..."));
        let task = Task {
            tool_use_id: tool_use_id.map(str::to_string),
            subagent: !line["subagent_type"].is_null() && tool_use_id.is_some(),
            title: description.clone(),
            foreground: line["is_backgrounded"] == false && child.is_none(),
            child,
        };
        let kind = text(&line["task_type"]);
        let summary = match kind {
            Some("plan") => "Plan task started".to_string(),
            Some(kind) => format!("{kind} task started"),
            None => "Task started".to_string(),
        };
        let payload = fields([
            ("taskId", json!(id)),
            ("taskType", json!(kind)),
            ("subagentType", json!(text(&line["subagent_type"]))),
            ("workflowName", json!(text(&line["workflow_name"]))),
            ("toolUseId", json!(tool_use_id)),
            ("detail", json!(description)),
        ]);
        let mut payload = payload;
        if let Some(workflow) = self.workflows.started(line) {
            payload["workflowTaskId"] = json!(workflow);
        }
        if kind == Some("local_workflow") {
            let input = tool_use_id.and_then(|id| calls.input(id));
            let script = claude_workflows::script_of(line, input);
            let mut told = script.map_or_else(Default::default, |script| {
                claude_workflows::script_fields(&script)
            });
            if !payload["workflowName"].is_null() {
                told.remove("workflowName");
            }
            if let Some(payload) = payload.as_object_mut() {
                payload.extend(told);
            }
        }
        let mut notice = row("info", "task.started", summary, payload);
        notice.child.clone_from(&task.child);
        self.tasks.insert(id.to_string(), task);
        Some(notice)
    }

    fn on_task_updated(&mut self, line: &Value) -> Option<Notice> {
        let id = line["task_id"].as_str()?;
        let patch = &line["patch"];
        let (status, moved) = (patch["status"].as_str(), patch["is_backgrounded"].as_bool());
        if status.is_none() && moved.is_none() {
            return None;
        }
        let ended = matches!(status, Some("completed" | "failed" | "killed"));
        if ended || moved == Some(false) {
            self.background.remove(id);
        }
        let task = self.tasks.get_mut(id);
        let (child, tool_use_id) = task.map_or((None, None), |task| {
            if ended || moved == Some(true) {
                task.foreground = false;
            } else if moved == Some(false) && task.child.is_none() {
                task.foreground = true;
            }
            let run = task.tool_use_id.clone().filter(|_| task.subagent);
            (task.child.clone(), run)
        });
        let summary = match status {
            Some("paused") => "Task paused",
            Some("killed") => "Task killed",
            _ if moved == Some(true) => "Task moved to background",
            _ => "Task updated",
        };
        let error = text(&patch["error"]).map(|error| cut(error, MAX_STRING_CHARS, "..."));
        let payload = fields([
            ("taskId", json!(id)),
            ("status", json!(status)),
            ("isBackgrounded", json!(moved)),
            ("toolUseId", json!(tool_use_id)),
            ("detail", json!(error)),
            ("workflowTaskId", json!(self.workflows.workflow_of(id))),
        ]);
        let tone = if status == Some("failed") {
            "error"
        } else {
            "info"
        };
        let mut notice = row(tone, "task.updated", summary, payload);
        notice.child = child;
        Some(notice)
    }

    /// The line lists everything that runs in the background; only new work is announced.
    fn on_background(&mut self, line: &Value, calls: &impl OpenCalls) -> Option<Notice> {
        let tasks = line["tasks"].as_array()?;
        let id = |task: &Value| task["task_id"].as_str().unwrap_or_default().to_string();
        let added: Vec<&Value> = tasks
            .iter()
            .filter(|task| !self.background.contains(&id(task)))
            .collect();
        self.background = tasks.iter().map(id).collect();
        for task in &self.background {
            if let Some(task) = self.tasks.get_mut(task) {
                task.foreground = false;
            }
        }
        let labels: Vec<&str> = added
            .iter()
            .filter_map(|task| text(&task["description"]).or_else(|| text(&task["task_type"])))
            .collect();
        let message = match labels.as_slice() {
            [] => return None,
            [label] => (*label).to_string(),
            _ => cut(
                &format!("{} tasks: {}", labels.len(), labels.join(", ")),
                200,
                "...",
            ),
        };
        // It usually comes before the tasks start, so the call that launched them owns it.
        let owner = |task: &Value| match self.tasks.get(&id(task)) {
            Some(known) => known.child.clone(),
            None => match calls.by_description(text(&task["description"])?) {
                Some(Caller::Child(child)) => Some(child),
                _ => None,
            },
        };
        let native = "background_tasks_changed";
        let mut notice = warning(&message, Some("Moved to background"), native, line);
        notice.child = added.first().and_then(|task| owner(task));
        Some(notice)
    }

    fn on_tool_progress(&mut self, line: &Value, calls: &impl OpenCalls) -> Option<Notice> {
        let id = line["tool_use_id"].as_str()?;
        // Newer CLIs number the signs of life of a quiet command: `<call>-heartbeat-0`.
        let id = id.split_once("-heartbeat-").map_or(id, |(call, _)| call);
        let parent = line["parent_tool_use_id"].as_str();
        let caller = calls.by_id(id).or_else(|| calls.by_id(parent?))?;
        let tool = text(&line["tool_name"]);
        let task = line["task_id"].as_str().map(|task| format!("task:{task}"));
        let data = fields([
            ("toolUseId", json!(id)),
            ("toolName", json!(tool)),
            ("summary", json!(task)),
            ("elapsedSeconds", line["elapsed_time_seconds"].clone()),
        ]);
        let payload = fields([
            ("itemType", json!("mcp_tool_call")),
            ("title", json!("MCP tool call")),
            ("detail", json!(task)),
            ("data", data),
        ]);
        let mut notice = row(
            "tool",
            "tool.updated",
            tool.unwrap_or("MCP tool call"),
            payload,
        );
        // One row per call, however long it runs.
        notice.id = Some(format!("provider-command-progress:{id}"));
        if let Caller::Child(child) = caller {
            notice.child = Some(child);
        }
        Some(notice)
    }

    /// Takes the answer of a `Workflow` call in; what it names lets the user resume the run.
    pub fn workflow_launched(&mut self, launch: &Launch) -> Option<Notice> {
        let id = self.workflows.launched(launch)?;
        let payload = fields([
            ("taskId", json!(id)),
            ("workflowRunId", json!(launch.run_id)),
            ("workflowScriptPath", json!(launch.script_path)),
        ]);
        Some(row("info", "task.updated", "Task updated", payload))
    }

    pub fn has_workflows(&self) -> bool {
        self.workflows.any()
    }

    /// Looks at what the agents of running workflows did.
    pub fn poll_workflows(&mut self) -> Vec<Notice> {
        let changed = self.workflows.poll().into_iter();
        let notice = |(id, agents)| {
            let shown = "Workflow agents";
            let payload = json!({
                "taskId": id, "detail": shown, "description": shown, "workflowAgents": agents,
            });
            row("info", "task.progress", "Reasoning update", payload)
        };
        changed.map(notice).collect()
    }

    /// The subagent a finished task ran, and how it ended.
    pub fn finished_subagent(&self, line: &Value) -> Option<(&str, &'static str)> {
        let status = match line["subtype"].as_str()? {
            "task_notification" => line["status"].as_str()?,
            "task_updated" => line["patch"]["status"].as_str()?,
            _ => return None,
        };
        let status = match status {
            "completed" => "completed",
            "failed" => "failed",
            "stopped" | "killed" => "stopped",
            _ => return None,
        };
        let task = self.tasks.get(line["task_id"].as_str()?)?;
        let id = task.tool_use_id.as_deref().filter(|_| task.subagent)?;
        Some((id, status))
    }

    /// The subagent a task line is about, whose own usage the line reports.
    pub fn subagent_of(&self, line: &Value) -> Option<&str> {
        let task = self.tasks.get(line["task_id"].as_str()?)?;
        task.tool_use_id.as_deref().filter(|_| task.subagent)
    }

    /// The running task of the subagent a call launched.
    pub fn task_of(&self, call: &str) -> Option<&str> {
        let mut tasks = self.tasks.iter();
        tasks
            .find(|(_, task)| task.subagent && task.tool_use_id.as_deref() == Some(call))
            .map(|(id, _)| id.as_str())
    }

    /// Ends what cannot outlive the turn. `status` is how the turn ended: `completed`,
    /// `failed` or `stopped`.
    pub fn finish(&mut self, status: &str) -> Vec<Notice> {
        let mut out = self.finish_compaction();
        for (id, task) in self.tasks.drain() {
            if task.foreground && !self.background.contains(&id) {
                out.push(task_completed(&id, &task, status, None, &Value::Null));
            }
        }
        out
    }

    /// Ends every task, because Claude is gone.
    pub fn abandon(&mut self) -> Vec<Notice> {
        let mut out = self.finish_compaction();
        let tasks = self.tasks.drain();
        out.extend(
            tasks.map(|(id, task)| task_completed(&id, &task, "stopped", None, &Value::Null)),
        );
        self.background.clear();
        out
    }

    fn finish_compaction(&mut self) -> Vec<Notice> {
        let failed = std::mem::take(&mut self.compacting);
        let notice = failed.then(|| compaction("Context compaction failed", "failed"));
        notice.into_iter().collect()
    }
}

fn task_completed(
    id: &str,
    task: &Task,
    status: &str,
    detail: Option<String>,
    usage: &Value,
) -> Notice {
    let (tone, summary) = match status {
        "failed" => ("error", "Task failed"),
        "stopped" => ("info", "Task stopped"),
        _ => ("info", "Task completed"),
    };
    let payload = fields([
        ("taskId", json!(id)),
        ("status", json!(status)),
        (
            "toolUseId",
            json!(task.tool_use_id.as_ref().filter(|_| task.subagent)),
        ),
        ("detail", json!(detail)),
        ("usage", usage.clone()),
    ]);
    let mut notice = row(tone, "task.completed", summary, payload);
    notice.child.clone_from(&task.child);
    notice
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `root` is an open call of the main conversation, `nested` one of a subagent.
    struct Calls;

    impl OpenCalls for Calls {
        fn by_id(&self, id: &str) -> Option<Caller> {
            match id {
                "root" => Some(Caller::Main),
                "nested" => Some(Caller::Child("child".into())),
                _ => None,
            }
        }
        fn by_description(&self, description: &str) -> Option<Caller> {
            (description == "inner").then(|| Caller::Child("child".into()))
        }
        fn input(&self, _: &str) -> Option<&Value> {
            None
        }
    }

    fn system(subtype: &str, mut fields: Value) -> Value {
        fields["type"] = json!("system");
        fields["subtype"] = json!(subtype);
        fields
    }

    #[test]
    fn a_task_stays_on_the_thread_that_started_it() {
        let mut notices = ClaudeNotices::default();
        let started = json!({ "task_id": "t", "tool_use_id": "nested", "task_type": "local_bash",
            "description": "serve " });
        let row = notices
            .on_line(&system("task_started", started), &Calls)
            .unwrap();
        assert_eq!(row.child.as_deref(), Some("child"));
        assert_eq!(row.summary, "local_bash task started");
        assert_eq!(
            row.payload,
            json!({ "taskId": "t", "taskType": "local_bash", "toolUseId": "nested",
                "detail": "serve" })
        );
        let ended = json!({ "task_id": "t", "status": "failed", "summary": "exit code 1" });
        let row = notices
            .on_line(&system("task_notification", ended), &Calls)
            .unwrap();
        assert_eq!((row.child.as_deref(), row.tone), (Some("child"), "error"));
        // Not a subagent, so its call does not end with it.
        assert_eq!(
            row.payload,
            json!({ "taskId": "t", "status": "failed", "detail": "exit code 1" })
        );
    }

    #[test]
    fn only_foreground_work_ends_with_the_turn() {
        let mut notices = ClaudeNotices::default();
        for id in ["front", "moved", "listed"] {
            let started = json!({ "task_id": id, "tool_use_id": "root", "is_backgrounded": false,
                "subagent_type": "Explore", "description": id });
            notices.on_line(&system("task_started", started), &Calls);
        }
        let moved = json!({ "task_id": "moved", "patch": { "is_backgrounded": true } });
        let row = notices
            .on_line(&system("task_updated", moved), &Calls)
            .unwrap();
        assert_eq!(row.summary, "Task moved to background");
        assert_eq!(row.payload["toolUseId"], "root");
        let listed = json!({ "tasks": [{ "task_id": "listed", "description": "listed" }] });
        let line = system("background_tasks_changed", listed);
        let row = notices.on_line(&line, &Calls).unwrap();
        assert_eq!(row.summary, "Moved to background");
        assert_eq!(row.payload["data"]["tasks"][0]["task_id"], "listed");
        assert_eq!(notices.on_line(&line, &Calls), None);
        notices.on_line(&system("status", json!({ "status": "compacting" })), &Calls);
        let left = notices.finish("stopped");
        assert_eq!(left.len(), 2);
        assert_eq!(left[0].summary, "Context compaction failed");
        assert_eq!(left[1].payload["taskId"], "front");
        assert_eq!(left[1].payload["status"], "stopped");
    }

    #[test]
    fn a_workflow_shows_its_plan_and_its_members() {
        let mut notices = ClaudeNotices::default();
        let script = "export const meta = { name: 'audit', phases: [{ title: 'Find' }] }";
        let started = json!({ "task_id": "w", "task_type": "local_workflow", "prompt": script });
        let row = notices
            .on_line(&system("task_started", started), &Calls)
            .unwrap();
        assert_eq!(row.payload["workflowName"], "audit");
        assert_eq!(row.payload["workflowPhases"][0]["title"], "Find");
        let member = json!({ "task_id": "m", "task_type": "remote" });
        notices.on_line(&system("task_started", member), &Calls);
        let ended = json!({ "task_id": "m", "status": "completed" });
        let row = notices
            .on_line(&system("task_notification", ended), &Calls)
            .unwrap();
        assert_eq!(row.payload["workflowTaskId"], "w");
        let launch = claude_workflows::launch(&json!({ "runId": "wf_abc123" }), "").unwrap();
        let row = notices.workflow_launched(&launch).unwrap();
        assert_eq!(
            row.payload,
            json!({ "taskId": "w", "workflowRunId": "wf_abc123" })
        );
    }

    #[test]
    fn notices_that_are_not_tasks() {
        let mut notices = ClaudeNotices::default();
        let mut on = |line: Value| notices.on_line(&line, &Calls);
        let retry = json!({ "attempt": 1, "max_retries": 10, "retry_delay_ms": 1500,
            "error_status": 529 });
        let row = on(system("api_retry", retry)).unwrap();
        assert_eq!(row.summary, "Request retry 1/10 in 2s (HTTP 529).");
        assert_eq!(
            on(system("hook_response", json!({ "outcome": "success" }))),
            None
        );
        let hook = |session: &str, code: i64| {
            system("hook_response", json!({ "outcome": "error", "exit_code": code,
                "session_id": session, "stderr": "bash: gone.cmd: No such file or directory" }))
        };
        let row = on(hook("notices-a", 127)).unwrap();
        assert_eq!((row.tone, row.summary.as_str()), ("info", "Hook command not found"));
        assert!(row.payload["message"].as_str().unwrap().starts_with("bash: gone.cmd"));
        assert_eq!(on(hook("notices-a", 127)), None);
        assert!(on(hook("notices-b", 127)).is_some());
        for _ in 0..2 {
            assert_eq!(on(hook("notices-a", 1)).unwrap().summary, "Lifecycle hook failed");
        }
        let login = json!({ "type": "auth_status", "isAuthenticating": true,
            "output": ["https://login/secret"] });
        let row = on(login).unwrap();
        assert!(!row.payload.to_string().contains("secret"));
        let progress = |id: &str| {
            json!({ "type": "tool_progress", "tool_use_id": id,
            "tool_name": "Bash", "elapsed_time_seconds": 3 })
        };
        assert_eq!(on(progress("gone")), None);
        let row = on(progress("nested")).unwrap();
        assert_eq!(row.child.as_deref(), Some("child"));
        assert_eq!(row.id.as_deref(), Some("provider-command-progress:nested"));
        let quiet = on(progress("nested-heartbeat-0")).unwrap();
        assert_eq!(quiet.payload["data"]["toolUseId"], "nested");
        assert_eq!(
            on(system("compact_boundary", json!({}))).unwrap().payload["state"],
            "compacted"
        );
    }
}
