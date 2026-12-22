//! The task list a provider keeps while it works, shown as `turn.tasks.updated` (TypeScript
//! `runtimeTaskList.ts` and `claudeTaskTracker.ts`). Each update carries the whole list.

use serde_json::{json, Map, Value};

pub(crate) const KIND: &str = "turn.tasks.updated";
pub(crate) const SUMMARY: &str = "Tasks updated";

fn text<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .filter_map(|key| value[*key].as_str())
        .map(str::trim)
        .find(|text| !text.is_empty())
}

fn item(task: Option<&str>, status: &Value) -> Option<Value> {
    let status = match status.as_str() {
        Some("completed") => "completed",
        Some("in_progress" | "inProgress") => "inProgress",
        _ => "pending",
    };
    let task = task.map(str::trim).filter(|task| !task.is_empty())?;
    Some(json!({ "task": task, "status": status }))
}

/// A Codex `turn/plan/updated` notification.
pub(crate) fn from_codex_plan(params: &Value) -> Value {
    let steps = params["plan"].as_array().into_iter().flatten();
    let tasks: Vec<Value> = steps
        .filter(|step| step.is_object())
        .filter_map(|step| item(step["step"].as_str().or(Some("task")), &step["status"]))
        .collect();
    with_explanation(tasks, &params["explanation"])
}

/// An ACP `plan` session update. An update without a usable entry says nothing.
pub(crate) fn from_acp_plan(update: &Value) -> Option<Value> {
    let entries = update["entries"].as_array()?;
    let tasks: Vec<Value> = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.is_object())
        .filter_map(|(index, entry)| {
            let unnamed = format!("Step {}", index + 1);
            let content = text(entry, &["content"]).unwrap_or(&unnamed);
            item(Some(content), &entry["status"])
        })
        .collect();
    (!tasks.is_empty()).then(|| with_explanation(tasks, &update["explanation"]))
}

/// The `steps` of Antigravity's `update_steps`.
pub(crate) fn from_acp_todos(todos: &Value) -> Option<Value> {
    let todos = todos.as_array()?.iter();
    let tasks: Vec<Value> = todos
        .filter_map(|todo| item(text(todo, &["content", "title"]), &todo["status"]))
        .collect();
    (!tasks.is_empty()).then(|| with_explanation(tasks, &Value::Null))
}

fn with_explanation(tasks: Vec<Value>, explanation: &Value) -> Value {
    let mut payload = json!({ "tasks": tasks });
    if let Some(explanation) = explanation.as_str().filter(|text| !text.is_empty()) {
        payload["explanation"] = json!(explanation);
    }
    payload
}

/// The input of Claude's `TodoWrite`, which replaces the list.
pub(crate) fn from_claude_todos(input: &Value) -> Option<Value> {
    let todos = input["todos"].as_array()?;
    let tasks: Vec<Value> = todos
        .iter()
        .filter_map(|todo| {
            let (content, active) = (text(todo, &["content"]), text(todo, &["activeForm"]));
            let running = matches!(todo["status"].as_str(), Some("in_progress" | "inProgress"));
            let task = if running {
                active.or(content)
            } else {
                content.or(active)
            };
            item(task, &todo["status"])
        })
        .collect();
    (!tasks.is_empty()).then(|| json!({ "tasks": tasks }))
}

/// Claude's tasks of one conversation, built from the results of its `TaskCreate`,
/// `TaskUpdate`, `TaskGet` and `TaskList` calls. A task is an object with `id`, `subject`,
/// `status` and, when known, `activeForm`.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ClaudeTasks(Vec<Map<String, Value>>);

fn task_id(value: &Value) -> Option<&str> {
    // Claude Code accepts these aliases, and streamed input is what the model wrote.
    text(value, &["taskId", "id", "task_id"])
}

impl ClaudeTasks {
    pub fn restore(saved: &Value) -> Self {
        let mut tasks = Self::default();
        for record in saved.as_array().into_iter().flatten() {
            tasks.put(record);
        }
        tasks
    }

    /// What [`Self::restore`] reads back.
    pub fn saved(&self) -> Value {
        json!(self.0)
    }

    pub fn is_tool(name: &str) -> bool {
        matches!(name, "TaskCreate" | "TaskUpdate" | "TaskGet" | "TaskList")
    }

    /// A list that is all done is not carried into the next turn.
    pub fn forget_finished(&mut self) {
        if self.0.iter().all(|task| task["status"] == "completed") {
            self.0.clear();
        }
    }

    pub fn is_unfinished(&self) -> bool {
        self.0.iter().any(|task| task["status"] != "completed")
    }

    pub fn payload(&self) -> Value {
        let tasks: Vec<Value> = self
            .0
            .iter()
            .filter_map(|task| {
                let task = Value::Object(task.clone());
                let subject = text(&task, &["subject"]);
                let shown = if task["status"] == "in_progress" {
                    text(&task, &["activeForm"]).or(subject)
                } else {
                    subject
                };
                item(shown, &task["status"])
            })
            .collect();
        json!({ "tasks": tasks })
    }

    fn position(&self, id: &str) -> Option<usize> {
        self.0.iter().position(|task| task["id"] == id)
    }

    fn remove(&mut self, id: &str) -> bool {
        let found = self.position(id);
        if let Some(index) = found {
            self.0.remove(index);
        }
        found.is_some()
    }

    /// Adds or updates the task a record describes; what the record leaves out is kept.
    fn put(&mut self, record: &Value) -> bool {
        let Some(id) = task_id(record) else {
            return false;
        };
        let index = self.position(id);
        let mut task = index.map(|i| self.0[i].clone()).unwrap_or_default();
        if let Some(subject) = text(record, &["subject"]) {
            task.insert("subject".into(), json!(subject));
        }
        if !task.contains_key("subject") {
            return false;
        }
        task.insert("id".into(), json!(id));
        if let Some(active) = text(record, &["activeForm", "active_form"]) {
            task.insert("activeForm".into(), json!(active));
        }
        match record["status"].as_str() {
            Some("deleted") => return self.remove(id),
            Some(status @ ("pending" | "in_progress" | "completed")) => {
                task.insert("status".into(), json!(status));
            }
            _ => {
                task.entry("status").or_insert(json!("pending"));
            }
        }
        match index {
            Some(index) => self.0[index] = task,
            None => self.0.push(task),
        }
        true
    }

    /// Applies the result of a successful task tool call. `structured` is the message's
    /// `tool_use_result`, `content` the result block's own content.
    pub fn apply(
        &mut self,
        tool: &str,
        input: &Value,
        structured: &Value,
        content: &Value,
    ) -> bool {
        let result = record(structured)
            .or_else(|| record(content))
            .unwrap_or(Value::Null);
        match tool {
            "TaskCreate" => {
                let Some(id) = task_id(&result["task"]) else {
                    return false;
                };
                let subject =
                    text(&result["task"], &["subject"]).or_else(|| text(input, &["subject"]));
                let active = text(input, &["activeForm", "active_form"]);
                self.put(&json!({
                    "id": id, "subject": subject, "activeForm": active, "status": "pending",
                }))
            }
            "TaskUpdate" => {
                if result["success"] == false {
                    return false;
                }
                match (task_id(input), input["status"].as_str()) {
                    (Some(id), Some("deleted")) => self.remove(id),
                    _ => self.put(input),
                }
            }
            "TaskGet" => match result.get("task") {
                Some(Value::Null) => task_id(input).is_some_and(|id| self.remove(id)),
                Some(task) => self.put(task),
                None => false,
            },
            "TaskList" => {
                let Some(listed) = result["tasks"].as_array() else {
                    return false;
                };
                let known = std::mem::take(self);
                for record in listed {
                    // Details the list leaves out stay as they were.
                    if let Some(index) = task_id(record).and_then(|id| known.position(id)) {
                        self.0.push(known.0[index].clone());
                    }
                    self.put(record);
                }
                true
            }
            _ => false,
        }
    }
}

/// The first JSON object in a tool result, which may be text or a list of text blocks.
fn record(value: &Value) -> Option<Value> {
    match value {
        Value::String(text) => record(&serde_json::from_str(text).ok()?),
        Value::Array(parts) => parts.iter().find_map(record),
        Value::Object(map) if map.get("type") == Some(&json!("text")) => record(&map["text"]),
        Value::Object(_) => Some(value.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_plans_become_task_lists() {
        assert_eq!(
            from_codex_plan(&json!({ "explanation": "why", "plan": [
                { "step": " read ", "status": "completed" }, { "status": "inProgress" }, 1,
            ] })),
            json!({ "explanation": "why", "tasks": [
                { "task": "read", "status": "completed" },
                { "task": "task", "status": "inProgress" },
            ] })
        );
        assert_eq!(from_acp_plan(&json!({ "entries": [] })), None);
        assert_eq!(
            from_acp_plan(&json!({ "entries": [{ "content": "a", "status": "in_progress" }, {}] })),
            Some(json!({ "tasks": [
                { "task": "a", "status": "inProgress" },
                { "task": "Step 2", "status": "pending" },
            ] }))
        );
        let todos = json!({ "todos": [
            { "content": "Build", "activeForm": "Building", "status": "in_progress" },
            { "content": "Test", "activeForm": "Testing", "status": "pending" },
        ] });
        assert_eq!(
            from_claude_todos(&todos).unwrap()["tasks"],
            json!([{ "task": "Building", "status": "inProgress" },
                { "task": "Test", "status": "pending" }])
        );
        assert_eq!(from_claude_todos(&json!({ "todos": [] })), None);
    }

    #[test]
    fn claude_task_tools_keep_one_list() {
        let mut tasks = ClaudeTasks::default();
        let created = |id: &str| json!({ "task": { "id": id, "subject": format!("Task {id}") } });
        let input = json!({ "subject": "x", "activeForm": "Doing 1" });
        assert!(tasks.apply("TaskCreate", &input, &created("1"), &Value::Null));
        // Without a structured result the text of the block is read.
        let content = json!([{ "type": "text", "text": created("2").to_string() }]);
        assert!(tasks.apply("TaskCreate", &json!({}), &Value::Null, &content));
        let start = json!({ "taskId": "1", "status": "in_progress" });
        assert!(tasks.apply(
            "TaskUpdate",
            &start,
            &json!({ "success": true }),
            &Value::Null
        ));
        assert!(!tasks.apply(
            "TaskUpdate",
            &start,
            &json!({ "success": false }),
            &Value::Null
        ));
        let unknown = json!({ "taskId": "9", "status": "completed" });
        assert!(!tasks.apply("TaskUpdate", &unknown, &Value::Null, &Value::Null));
        assert_eq!(
            tasks.payload()["tasks"],
            json!([{ "task": "Doing 1", "status": "inProgress" },
                { "task": "Task 2", "status": "pending" }])
        );
        assert_eq!(ClaudeTasks::restore(&tasks.saved()), tasks);

        let list = json!({ "tasks": [{ "id": "1", "status": "completed" }, { "id": "3" }] });
        assert!(tasks.apply("TaskList", &json!({}), &list, &Value::Null));
        assert_eq!(
            tasks.payload()["tasks"],
            json!([{ "task": "Task 1", "status": "completed" }])
        );
        tasks.forget_finished();
        assert_eq!(tasks, ClaudeTasks::default());
    }
}
