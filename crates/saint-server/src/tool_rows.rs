//! Tool rows of a transcript: the `tool.started`, `tool.updated` and `tool.completed` activities
//! the web builds its command, file and tool cards from (TypeScript item lifecycle in
//! `ClaudeAdapter.ts`, `CodexAdapter.ts` and `AcpRuntimeModel.ts`, and their projection in
//! `providerRuntimeActivityProjection.ts`).

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use serde_json::{json, Map, Value};

use crate::rpc::orchestration::native_subagents::{
    claude_subagent_receiver_data, codex_collab_item, is_claude_subagent_tool,
};

pub(crate) const MAX_DETAIL_CHARS: usize = 180;
const MAX_DATA_CHARS: usize = 16_000;
pub(crate) const MAX_STRING_CHARS: usize = 2_000;
const TRUNCATED: &str = "__saintTruncated";
/// It stands in for Claude's own shell, and its row looks the same.
const SAINT_SHELL: &str = "mcp__saint__saint_shell";
/// How often a running call may update its row; its completion always does.
const UPDATE_INTERVAL: Duration = Duration::from_secs(1);

/// One activity: its kind, summary and payload. The tone is always `tool`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ToolRow {
    pub kind: &'static str,
    pub summary: String,
    pub payload: Value,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Started,
    Updated,
    Completed,
}

struct Item<'a> {
    phase: Phase,
    item_type: &'a str,
    status: Option<&'a str>,
    title: Option<&'a str>,
    detail: Option<&'a str>,
    data: &'a Value,
}

/// `None` for items that are not tool calls, such as a plan.
fn row(item: Item<'_>) -> Option<ToolRow> {
    if !matches!(
        item.item_type,
        "command_execution"
            | "file_change"
            | "mcp_tool_call"
            | "dynamic_tool_call"
            | "collab_agent_tool_call"
            | "web_search"
            | "image_view"
            | "image_generation"
    ) {
        return None;
    }
    let title = item.title.map(str::trim).filter(|title| !title.is_empty());
    let mut payload = json!({ "itemType": item.item_type, "data": bounded_data(item.data) });
    if let Some(status) = item.status {
        payload["status"] = json!(status);
    }
    if let Some(title) = title {
        payload["title"] = json!(title);
    }
    if let Some(detail) = item.detail.filter(|detail| !detail.is_empty()) {
        payload["detail"] = json!(cut(detail, MAX_DETAIL_CHARS, "..."));
    }
    let (kind, summary) = match item.phase {
        Phase::Started => (
            "tool.started",
            format!("{} started", title.unwrap_or("Tool")),
        ),
        Phase::Updated => ("tool.updated", title.unwrap_or("Tool updated").to_string()),
        Phase::Completed => ("tool.completed", title.unwrap_or("Tool").to_string()),
    };
    Some(ToolRow {
        kind,
        summary,
        payload,
    })
}

/// The provider's id of the call a tool row is about. Rows written before they had an
/// `itemType` carry it at the top.
pub(crate) fn call_id(payload: &Value) -> Option<&str> {
    let nested = &payload["data"];
    [&nested["toolCallId"], &nested["item"]["id"]]
        .into_iter()
        .chain(["toolUseId", "toolCallId", "id"].map(|key| &payload[key]))
        .find_map(Value::as_str)
        .filter(|id| !id.is_empty())
}

/// Whether a row says how its call ended. A provider that is stopped leaves the row open, or
/// closes it as failed without a word of what the tool did.
fn tells_outcome(kind: &str, payload: &Value) -> bool {
    let data = &payload["data"];
    let status = payload["status"].as_str();
    if status == Some("completed") {
        // Codex completes an item it gave up on in the state it had.
        return data["item"]["status"] != "inProgress";
    }
    if kind != "tool.completed" || status != Some("failed") {
        return kind == "tool.completed";
    }
    let said = |value: &Value| match value {
        Value::Null => false,
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(items) => !items.is_empty(),
        _ => true,
    };
    if let Some(error) = data["state"]["error"].as_str() {
        // OpenCode: "Tool execution aborted", "Tool execution was interrupted".
        let error = error.to_lowercase();
        let stopped = ["aborted", "interrupted"].iter().any(|word| error.ends_with(word));
        return !(error.starts_with("tool") && stopped);
    }
    let item = &data["item"];
    if item["type"] == "commandExecution" {
        return !item["exitCode"].is_null();
    }
    item.is_object() || said(&data["result"]) || said(&data["rawOutput"]) || said(&data["content"])
}

/// What a call was to do, as `Bash: ls -l`.
fn call_summary(payload: &Value) -> String {
    let data = &payload["data"];
    let item = &data["item"];
    let title = [&data["toolName"], &data["tool"], &item["tool"], &payload["title"]];
    let title = title.into_iter().find_map(text).unwrap_or("Tool");
    // Claude's detail already names the tool.
    if let Some(detail) = text(&payload["detail"]).filter(|said| said.starts_with(&format!("{title}: "))) {
        return detail.to_string();
    }
    let input = [&data["input"], &data["rawInput"], &item["arguments"]];
    let input = input.into_iter().find(|input| !input.is_null()).unwrap_or(&Value::Null);
    let command = [&item["command"], &data["command"], &input["command"], &input["CommandLine"]];
    let changes = item["changes"].as_array().into_iter().flatten();
    let changed: Vec<&str> = changes.filter_map(|change| text(&change["path"])).collect();
    let about = command.into_iter().find_map(command_value);
    let about = about
        .or_else(|| (!changed.is_empty()).then(|| changed.join(", ")))
        .or_else(|| {
            let keys = ["filePath", "file_path", "path", "url", "query", "pattern", "description"];
            keys.iter().find_map(|key| text(&input[*key])).map(str::to_string)
        })
        .or_else(|| location_subject(&data["locations"]))
        .or_else(|| match input {
            Value::Object(fields) if !fields.is_empty() => Some(input.to_string()),
            _ => None,
        });
    match about {
        Some(about) => format!("{title}: {about}"),
        None => title.to_string(),
    }
}

/// The calls among a turn's rows, which are oldest first, whose outcome nobody reported.
pub(crate) fn unsettled_calls(rows: &[(String, Value)]) -> Vec<String> {
    let mut calls: Vec<(&str, &Value, bool)> = Vec::new();
    for (kind, payload) in rows {
        let Some(id) = call_id(payload) else { continue };
        let told = tells_outcome(kind, payload);
        match calls.iter_mut().find(|(known, ..)| *known == id) {
            Some((_, last, settled)) => {
                *last = payload;
                *settled |= told;
            }
            None => calls.push((id, payload, told)),
        }
    }
    let open = calls.into_iter().filter(|(.., settled)| !settled);
    open.map(|(_, payload, _)| call_summary(payload)).collect()
}

// ---------------------------------------------------------------------------
// Claude
// ---------------------------------------------------------------------------

/// The tool calls of one Claude conversation that wait for their result.
#[derive(Default)]
pub(crate) struct ClaudeCalls {
    open: HashMap<String, (String, Value)>,
    /// Subagents that go on after their launch was answered.
    agents: HashMap<String, (String, Value)>,
    /// The calls whose subagent Claude reported to run in the background.
    in_background: HashSet<String>,
}

/// A call and its result.
pub(crate) struct ClaudeResult {
    pub tool: String,
    pub input: Value,
    /// It launched a subagent that works on in the background.
    pub background: bool,
    pub row: Option<ToolRow>,
}

impl ClaudeCalls {
    /// Takes a `tool_use` block in.
    pub fn started(&mut self, block: &Value) -> Option<ToolRow> {
        let id = block["id"].as_str().unwrap_or_default();
        let tool = block["name"].as_str().unwrap_or("tool");
        let input = match &block["input"] {
            Value::Null => json!({}),
            input => input.clone(),
        };
        let row = claude_row(Phase::Started, tool, &input, id, Map::new(), "inProgress");
        self.open.insert(id.to_string(), (tool.to_string(), input));
        row
    }

    /// Takes a `tool_result` block in; `structured` is its message's `tool_use_result`. `None`
    /// for a call this conversation did not make, or one that already has its result.
    pub fn finished(&mut self, block: &Value, structured: &Value) -> Option<ClaudeResult> {
        let id = block["tool_use_id"].as_str()?;
        let (tool, input) = self.open.remove(id)?;
        let mut extra = Map::new();
        let background = match structured["status"].as_str() {
            _ if block["is_error"] == true => false,
            Some("async_launched" | "remote_launched") => is_claude_subagent_tool(&tool),
            Some("completed") => false,
            _ => self.works_on(id, &tool, &input),
        };
        self.in_background.remove(id);
        if background {
            extra.insert("background".into(), json!(true));
            self.agents
                .insert(id.to_string(), (tool.clone(), input.clone()));
        }
        let mut result = block.clone();
        if tool == SAINT_SHELL {
            // Views read the output of a command where Claude's own shell puts it.
            if let Some(parts) = block["content"].as_array() {
                let texts: Vec<&str> = parts.iter().filter_map(|part| part["text"].as_str()).collect();
                result["content"] = json!(texts.join("\n"));
            }
        }
        extra.insert("result".into(), result);
        let status = if block["is_error"] == true {
            "failed"
        } else {
            "completed"
        };
        let row = claude_row(Phase::Completed, &tool, &input, id, extra, status);
        Some(ClaudeResult {
            tool,
            input,
            background,
            row,
        })
    }

    /// Whether a call still waits for its result.
    pub fn has(&self, id: &str) -> bool {
        self.open.contains_key(id)
    }

    /// Whether an open call launched work described like this.
    pub fn describes(&self, description: &str) -> bool {
        self.open
            .values()
            .any(|(_, input)| text(&input["description"]) == Some(description))
    }

    /// An open call: its tool and input.
    pub fn call(&self, id: &str) -> Option<&(String, Value)> {
        self.open.get(id)
    }

    /// Updates the row of a subagent's launch with the effort Saint chose for it.
    pub fn set_effort(&mut self, id: &str, effort: &str) -> Option<ToolRow> {
        let (tool, input) = self.open.get_mut(id)?;
        input["effort"] = json!(effort);
        claude_row(Phase::Updated, tool, input, id, Map::new(), "inProgress")
    }

    /// Updates the row of a background subagent with how it ended.
    pub fn agent_finished(&mut self, id: &str, status: &str) -> Option<ToolRow> {
        let (tool, input) = self.agents.remove(id)?;
        let mut extra = Map::new();
        extra.insert("agentStates".into(), json!({ id: { "status": status } }));
        claude_row(Phase::Updated, &tool, &input, id, extra, "completed")
    }

    /// Claude reported that the subagent of an open call runs in the background, or no longer.
    pub fn set_background(&mut self, id: &str, background: bool) {
        if background && self.open.contains_key(id) {
            self.in_background.insert(id.to_string());
        } else {
            self.in_background.remove(id);
        }
    }

    /// Whether the subagent of a call goes on without the call.
    fn works_on(&self, id: &str, tool: &str, input: &Value) -> bool {
        is_claude_subagent_tool(tool)
            && (input["run_in_background"] == true || self.in_background.contains(id))
    }

    /// The subagents whose result is still awaited.
    pub fn open_subagents(&self) -> Vec<String> {
        let open = self.open.iter();
        open.filter(|(_, (tool, _))| is_claude_subagent_tool(tool))
            .filter(|(id, (tool, input))| !self.works_on(id, tool, input))
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Closes the calls the turn left without a result.
    pub fn close(&mut self, finished: bool) -> Vec<ToolRow> {
        let status = if finished { "completed" } else { "failed" };
        let in_background = std::mem::take(&mut self.in_background);
        self.open
            .drain()
            .filter_map(|(id, (tool, input))| {
                let mut extra = Map::new();
                let foreground = input["run_in_background"] != true && !in_background.contains(&id);
                if !finished && is_claude_subagent_tool(&tool) && foreground {
                    let states = json!({ id.as_str(): { "status": "stopped" } });
                    extra.insert("agentStates".into(), states);
                }
                claude_row(Phase::Completed, &tool, &input, &id, extra, status)
            })
            .collect()
    }
}

/// What a `tool_result` block says.
pub(crate) fn result_text(block: &Value) -> String {
    let content = &block["content"];
    let said = content.as_str().map(str::to_string);
    said.or_else(|| joined_text(content)).unwrap_or_default()
}

/// The row of a tool result whose call the CLI does not report.
pub(crate) fn unnamed_result(block: &Value) -> Option<ToolRow> {
    let failed = block["is_error"] == true;
    row(Item {
        phase: Phase::Completed,
        item_type: "dynamic_tool_call",
        status: Some(if failed { "failed" } else { "completed" }),
        title: Some("Tool call"),
        detail: None,
        data: &json!({ "toolCallId": block["tool_use_id"], "result": block }),
    })
}

fn claude_row(
    phase: Phase,
    tool: &str,
    input: &Value,
    id: &str,
    extra: Map<String, Value>,
    status: &str,
) -> Option<ToolRow> {
    let tool = if tool == SAINT_SHELL { "Bash" } else { tool };
    let item_type = claude_item_type(tool);
    let mut data = json!({ "toolCallId": id, "callId": id, "toolName": tool, "input": input });
    let fields = data.as_object_mut()?;
    if is_claude_subagent_tool(tool) {
        if let Value::Object(receiver) = claude_subagent_receiver_data(id, input) {
            fields.extend(receiver);
        }
    }
    fields.extend(extra);
    row(Item {
        phase,
        item_type,
        status: Some(status),
        title: Some(claude_title(item_type)),
        detail: Some(&crate::provider_requests::claude_request_detail(
            tool, input,
        )),
        data: &data,
    })
}

fn claude_title(item_type: &str) -> &'static str {
    match item_type {
        "command_execution" => "Command run",
        "file_change" => "File change",
        "mcp_tool_call" => "MCP tool call",
        "collab_agent_tool_call" => "Subagent task",
        "web_search" => "Web search",
        "image_view" => "Image view",
        "image_generation" => "Image generation",
        _ => "Tool call",
    }
}

const IMAGE_TOOLS: [&str; 3] = ["image_gen", "image_edit", "generate_image"];

/// TypeScript `classifyToolItemType`.
pub(crate) fn claude_item_type(tool: &str) -> &'static str {
    let name = tool.to_lowercase();
    let has = |parts: &[&str]| parts.iter().any(|part| name.contains(part));
    let native = name
        .strip_prefix("mcp__")
        .and_then(|rest| rest.split_once("__"))
        .filter(|(server, _)| !server.is_empty())
        .map_or(name.as_str(), |(_, tool)| tool);
    if IMAGE_TOOLS.contains(&native.trim()) {
        "image_generation"
    } else if has(&["todo"])
        || matches!(
            name.as_str(),
            "taskcreate" | "taskupdate" | "taskget" | "tasklist"
        )
    {
        "plan"
    } else if name == "task" || has(&["agent"]) {
        "collab_agent_tool_call"
    } else if has(&["bash", "command", "shell", "terminal"]) {
        "command_execution"
    } else if has(&[
        "edit", "write", "file", "patch", "replace", "create", "delete",
    ]) {
        "file_change"
    } else if has(&["mcp"]) {
        "mcp_tool_call"
    } else if has(&["websearch", "web search"]) {
        "web_search"
    } else if has(&["image"]) {
        "image_view"
    } else {
        "dynamic_tool_call"
    }
}

// ---------------------------------------------------------------------------
// Codex
// ---------------------------------------------------------------------------

/// The row of a Codex `item/started` or `item/completed` notification.
pub(crate) fn codex_row(completed: bool, params: &Value) -> Option<ToolRow> {
    let phase = if completed {
        Phase::Completed
    } else {
        Phase::Started
    };
    let item = &params["item"];
    let raw_type = item["type"].as_str()?;
    if raw_type == "subAgentActivity" {
        let mut data = params.clone();
        data["item"] = codex_collab_item(item)?;
        return row(Item {
            phase,
            item_type: "collab_agent_tool_call",
            status: Some(if completed { "completed" } else { "inProgress" }),
            title: Some("Subagent"),
            detail: None,
            data: &data,
        });
    }
    let item_type = codex_item_type(raw_type);
    let title = match item_type {
        "command_execution" => "Ran command".to_string(),
        "file_change" => "File change".to_string(),
        "mcp_tool_call" => codex_tool_title(item).unwrap_or_else(|| "MCP tool call".into()),
        "dynamic_tool_call" => codex_tool_title(item).unwrap_or_else(|| "Tool call".into()),
        "web_search" => "Web search".to_string(),
        "image_view" => "Image view".to_string(),
        "image_generation" => "Generated image".to_string(),
        _ => String::new(),
    };
    let status = match (completed, item["status"].as_str()) {
        (false, _) => "inProgress",
        (true, Some(status @ ("failed" | "declined"))) => status,
        (true, _) => "completed",
    };
    let image = codex_generated_image(item);
    let (detail, data) = match image {
        Some(path) => {
            let mut artifact = json!({ "kind": "codex.generated_image", "path": path });
            if let Some(id) = text(&item["id"]) {
                artifact["callId"] = json!(id);
            }
            (Some(path.to_string()), artifact)
        }
        None => {
            let mut data = params.clone();
            if let (true, Some(item)) = (
                item_type == "image_generation",
                data["item"].as_object_mut(),
            ) {
                // The picture itself.
                item.remove("result");
            }
            (codex_detail(params), data)
        }
    };
    row(Item {
        phase,
        item_type,
        status: Some(status),
        title: Some(&title),
        detail: detail.as_deref(),
        data: &data,
    })
}

/// Where Codex saved the picture an image generation item made.
pub(crate) fn codex_generated_image(item: &Value) -> Option<&str> {
    if codex_item_type(item["type"].as_str()?) != "image_generation" {
        return None;
    }
    ["saved_path", "savedPath", "path", "file_path"]
        .iter()
        .find_map(|key| text(&item[*key]))
}

/// The markdown that shows generated pictures `said` does not show yet.
pub(crate) fn generated_images_markdown(paths: &[String], said: &str) -> Option<String> {
    let mut shown: Vec<String> = Vec::new();
    for path in paths.iter().filter(|path| !said.contains(path.as_str())) {
        let link = if path.contains([')', ' ', '%']) {
            let escaped = path.replace('%', "%25").replace('>', "%3E");
            format!("<{}>", escaped.replace(')', "%29"))
        } else {
            path.clone()
        };
        let markdown = format!("![Generated image]({link})");
        if !shown.contains(&markdown) {
            shown.push(markdown);
        }
    }
    (!shown.is_empty()).then(|| shown.join("\n\n"))
}

fn text(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn codex_tool_title(item: &Value) -> Option<String> {
    let app = &item["appContext"];
    let action = [
        &app["actionName"],
        &item["title"],
        &item["tool"],
        &item["name"],
    ]
    .into_iter()
    .find_map(text)?;
    Some(match text(&app["appName"]) {
        Some(name) if !action.to_lowercase().contains(&name.to_lowercase()) => {
            format!("{action} in {name}")
        }
        _ => action.to_string(),
    })
}

fn joined_text(value: &Value) -> Option<String> {
    let parts: Vec<&str> = value
        .as_array()?
        .iter()
        .filter_map(|part| {
            text(part)
                .or_else(|| text(&part["text"]))
                .or_else(|| text(&part["summary"]))
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

fn codex_detail(params: &Value) -> Option<String> {
    let item = &params["item"];
    let field = |key: &str| text(&item[key]).map(ToString::to_string);
    field("command")
        .or_else(|| field("title"))
        .or_else(|| field("summary"))
        .or_else(|| joined_text(&item["summary"]))
        .or_else(|| joined_text(&item["content"]))
        .or_else(|| {
            [
                "review",
                "text",
                "saved_path",
                "savedPath",
                "path",
                "file_path",
                "prompt",
            ]
            .into_iter()
            .find_map(field)
        })
        .or_else(|| text(&item["result"]["command"]).map(ToString::to_string))
}

/// TypeScript `toCanonicalItemType`, for the item types that become tool activities.
fn codex_item_type(raw: &str) -> &'static str {
    let name: String = raw
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_lowercase();
    let has = |part: &str| name.contains(part);
    if has("imagegeneration") {
        "image_generation"
    } else if has("plan") || has("todo") {
        "plan"
    } else if has("command") {
        "command_execution"
    } else if has("filechange") || has("patch") || has("edit") {
        "file_change"
    } else if has("mcp") {
        "mcp_tool_call"
    } else if has("dynamictool") {
        "dynamic_tool_call"
    } else if has("collab") {
        "collab_agent_tool_call"
    } else if has("websearch") {
        "web_search"
    } else if has("image") {
        "image_view"
    } else {
        "unknown"
    }
}

// ---------------------------------------------------------------------------
// ACP
// ---------------------------------------------------------------------------

const SUBAGENT_KIND: &str = "agent";
const IMAGE_KIND: &str = "image_generation";

/// The last row of a call, so that one which reports often does not fill the thread.
#[derive(Default)]
struct Shown(Option<(ToolRow, Instant)>);

impl Shown {
    fn pass(&mut self, row: ToolRow, phase: Phase, now: Instant) -> Option<ToolRow> {
        if let Some((last, at)) = &self.0 {
            let early = phase == Phase::Updated
                && last.kind == row.kind
                && now.duration_since(*at) < UPDATE_INTERVAL;
            if early || *last == row {
                return None;
            }
        }
        self.0 = Some((row.clone(), now));
        Some(row)
    }
}

/// The tool calls of one OpenCode turn, by call id.
#[derive(Default)]
pub(crate) struct OpenCodeCalls(HashMap<String, Shown>);

impl OpenCodeCalls {
    /// Takes a `tool` message part in. `None` when it changes nothing worth a row.
    pub fn on_part(&mut self, part: &Value, now: Instant) -> Option<ToolRow> {
        let id = text(&part["callID"])?;
        let tool = text(&part["tool"])?;
        // The task list and the question card show these.
        if matches!(tool, "todowrite" | "todoread" | "question") {
            return None;
        }
        let state = &part["state"];
        let (phase, status, detail) = match state["status"].as_str() {
            Some("pending") => (Phase::Started, "inProgress", None),
            Some("completed") => (Phase::Completed, "completed", text(&state["output"])),
            Some("error") => (Phase::Completed, "failed", text(&state["error"])),
            _ => (Phase::Updated, "inProgress", text(&state["title"])),
        };
        let title = (phase == Phase::Updated).then(|| text(&state["title"]));
        let mut data = json!({
            "tool": tool, "toolName": tool, "toolCallId": id, "callID": id, "state": state,
        });
        if !state["input"].is_null() {
            data["input"] = state["input"].clone();
        }
        if let Some(child) = opencode_subagent(part) {
            let works = state["metadata"]["background"] == true || status == "inProgress";
            let ended = text(&state["metadata"]["ended"]);
            let state = ended.unwrap_or(if works { "running" } else { status });
            data["receiverThreadId"] = json!(child);
            data["agentStates"] = json!({ child: { "status": state } });
        }
        let row = row(Item {
            phase,
            item_type: opencode_item_type(tool),
            status: Some(status),
            title: title.flatten().or(Some(tool)),
            detail,
            data: &data,
        })?;
        self.0
            .entry(id.to_string())
            .or_default()
            .pass(row, phase, now)
    }
}

/// The session of the subagent a tool part started.
pub(crate) fn opencode_subagent(part: &Value) -> Option<&str> {
    let metadata = [&part["state"]["metadata"], &part["metadata"]];
    metadata
        .into_iter()
        .find_map(|about| text(&about["sessionId"]).or_else(|| text(&about["sessionID"])))
}

/// TypeScript `toToolLifecycleItemType`.
fn opencode_item_type(tool: &str) -> &'static str {
    let name = tool.to_lowercase();
    let has = |parts: &[&str]| parts.iter().any(|part| name.contains(part));
    if has(&["bash", "command"]) {
        "command_execution"
    } else if has(&["edit", "write", "patch"]) {
        "file_change"
    } else if has(&["web"]) {
        "web_search"
    } else if has(&["mcp"]) {
        "mcp_tool_call"
    } else if has(&["image"]) {
        "image_view"
    } else if has(&["task", "agent"]) {
        "collab_agent_tool_call"
    } else {
        "dynamic_tool_call"
    }
}

/// The tool calls of one ACP turn. Updates are sparse, so each builds on what is known.
#[derive(Default)]
pub(crate) struct AcpCalls(HashMap<String, AcpCall>);

#[derive(Default)]
struct AcpCall {
    kind: Option<String>,
    title: Option<String>,
    status: Option<&'static str>,
    detail: Option<String>,
    data: Map<String, Value>,
    shown: Shown,
}

impl AcpCalls {
    /// Whether a subagent is at work, which can stay silent for long.
    pub fn runs_subagent(&self) -> bool {
        self.0.values().any(|call| {
            call.kind.as_deref() == Some(SUBAGENT_KIND)
                && !matches!(call.status, Some("completed" | "failed"))
        })
    }

    /// Whether a call starts a subagent.
    pub fn is_subagent(&self, id: &str) -> bool {
        let call = self.0.get(id);
        call.is_some_and(|call| call.kind.as_deref() == Some(SUBAGENT_KIND))
    }

    /// Adds what is known about a call besides the agent's own updates.
    pub fn describe(&mut self, id: &str, about: Map<String, Value>) {
        if let Some(call) = self.0.get_mut(id) {
            if !about.is_empty() {
                call.data.extend(about);
                call.shown = Shown::default();
            }
        }
    }

    /// Why a call failed, in the agent's own words.
    pub fn failure(&self, id: &str) -> Option<String> {
        let call = self.0.get(id)?;
        let said = call.detail.clone().or_else(|| call.title.clone());
        (call.status == Some("failed")).then(|| said.unwrap_or_else(|| "Tool call failed.".into()))
    }

    /// Takes a `tool_call` or `tool_call_update` in. `None` when it changes nothing worth a row.
    pub fn on_update(&mut self, update: &Value, now: Instant) -> Option<ToolRow> {
        let id = text(&update["toolCallId"])?;
        let call = self.0.entry(id.to_string()).or_default();
        let fallback = (update["sessionUpdate"] == "tool_call").then_some("pending");
        call.merge(parse_acp_call(id, update, fallback));
        let (phase, status) = match call.status {
            Some("pending") => (Phase::Started, Some("inProgress")),
            Some("completed") => (Phase::Completed, Some("completed")),
            Some("failed") => (Phase::Completed, Some("failed")),
            status => (Phase::Updated, status),
        };
        let row = row(Item {
            phase,
            item_type: acp_item_type(call.kind.as_deref()),
            status,
            title: call.title.as_deref(),
            detail: call.detail.as_deref(),
            data: &Value::Object(call.data.clone()),
        })?;
        call.shown.pass(row, phase, now)
    }
}

impl AcpCall {
    fn merge(&mut self, next: Self) {
        let special = matches!(self.kind.as_deref(), Some(IMAGE_KIND | SUBAGENT_KIND));
        // A completion often repeats the generic kind without the tool's own name.
        let keeps_kind = special
            && next.kind.as_deref() == Some("other")
            && native_tool_name(&next.data).is_none();
        if !keeps_kind && next.kind.is_some() {
            self.kind = next.kind;
        }
        self.status = next.status.or(self.status);
        let kind = self.kind.as_deref();
        if let Some(title) = next.title {
            if !is_generic_title(&title, kind) {
                self.title = Some(title);
            } else if let Some(action) = action_title(kind, self.status) {
                self.title = Some(action.to_string());
            } else if self.title.is_none() {
                self.title = Some(title);
            }
        }
        if (kind != Some(SUBAGENT_KIND) || self.status == Some("failed") || self.detail.is_none())
            && next.detail.is_some()
        {
            self.detail = next.detail;
        }
        self.data.extend(next.data);
        if let Some(kind @ (IMAGE_KIND | SUBAGENT_KIND)) = self.kind.as_deref() {
            self.data.insert("kind".into(), json!(kind));
        }
    }
}

fn native_tool_name(data: &Map<String, Value>) -> Option<&str> {
    let input = data.get("rawInput")?;
    ["_toolName", "toolName", "tool_name"]
        .iter()
        .find_map(|key| input[*key].as_str())
}

fn plain(title: &str) -> String {
    let lower = title.to_lowercase();
    lower.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_generic_title(title: &str, kind: Option<&str>) -> bool {
    match plain(title).as_str() {
        "tool" | "terminal" | "tool call" => true,
        "find" => kind == Some("search"),
        "read" | "read file" => kind == Some("read"),
        _ => false,
    }
}

fn action_title(kind: Option<&str>, status: Option<&str>) -> Option<&'static str> {
    let running = !matches!(status, Some("completed" | "failed"));
    let (now, done) = match kind? {
        IMAGE_KIND => ("Image generation", "Image generation"),
        "execute" => ("Ran command", "Ran command"),
        "edit" => ("Editing", "Edited"),
        "delete" => ("Deleting", "Deleted"),
        "move" => ("Moving", "Moved"),
        "search" => ("Searching", "Searched"),
        "fetch" => ("Fetching", "Fetched"),
        "read" => ("Reading", "Read"),
        _ => return None,
    };
    Some(if running { now } else { done })
}

fn command_value(value: &Value) -> Option<String> {
    if let Some(command) = text(value) {
        return Some(command.to_string());
    }
    let parts: Vec<&str> = value.as_array()?.iter().filter_map(text).collect();
    (!parts.is_empty()).then(|| parts.join(" "))
}

fn acp_command(input: &Value, title: Option<&str>) -> Option<String> {
    let direct = ["command", "CommandLine", "cmd"]
        .iter()
        .map(|key| &input[*key])
        .find(|value| !value.is_null())
        .and_then(command_value);
    let program = || {
        let program = text(&input["executable"])?;
        Some(match command_value(&input["args"]) {
            Some(args) => format!("{program} {args}"),
            None => program.to_string(),
        })
    };
    let quoted = || {
        let (_, rest) = title?.split_once('`')?;
        let (command, _) = rest.split_once('`')?;
        Some(command.trim().to_string()).filter(|command| !command.is_empty())
    };
    direct.or_else(program).or_else(quoted)
}

fn content_text(content: &Value) -> Option<String> {
    let parts: Vec<&str> = content
        .as_array()?
        .iter()
        .filter(|entry| entry["type"] == "content" && entry["content"]["type"] == "text")
        .filter_map(|entry| text(&entry["content"]["text"]))
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn content_subject(content: &Value) -> Option<String> {
    for entry in content.as_array().into_iter().flatten() {
        let nested = &entry["content"];
        let subject = match (entry["type"].as_str(), nested["type"].as_str()) {
            (Some("diff"), _) => &entry["path"],
            (Some("content"), Some("resource_link")) => ["title", "name", "uri"]
                .iter()
                .map(|key| &nested[*key])
                .find(|value| !value.is_null())
                .unwrap_or(&Value::Null),
            (Some("content"), Some("resource")) => &nested["resource"]["uri"],
            _ => continue,
        };
        return text(subject).map(ToString::to_string);
    }
    content_text(content)
}

fn location_subject(locations: &Value) -> Option<String> {
    let paths: Vec<String> = locations
        .as_array()?
        .iter()
        .filter_map(|location| {
            let path = text(&location["path"])?;
            Some(match location["line"].as_u64() {
                Some(line) => format!("{path}:{line}"),
                None => path.to_string(),
            })
        })
        .collect();
    match paths.as_slice() {
        [] => None,
        [path] => Some(path.clone()),
        [path, rest @ ..] => Some(format!("{path} +{} more", rest.len())),
    }
}

/// TypeScript `summarizeToolRawOutput`.
fn raw_output_detail(output: &Value) -> Option<String> {
    let first_line = |value: &Value| {
        let mut lines = value.as_str()?.lines().map(str::trim);
        lines.find(|line| !line.is_empty()).map(ToString::to_string)
    };
    let plural = |count: u64, noun: &str| {
        let ending = if count == 1 { "" } else { "s" };
        format!("{count} {noun}{ending}")
    };
    if output["isError"] == true || output["is_error"] == true {
        let nested = &output["output"];
        let error = [
            &nested["Error"],
            &nested["error"],
            &output["error"],
            &output["message"],
        ]
        .into_iter()
        .find(|value| !value.is_null())
        .and_then(first_line);
        if error.is_some() {
            return error;
        }
    }
    if let Some(files) = output["totalFiles"].as_u64() {
        let cut = if output["truncated"] == true {
            " (truncated)"
        } else {
            ""
        };
        return Some(format!("{} found{cut}", plural(files, "file")));
    }
    if let Some(content) = output["content"].as_str() {
        return Some(format!(
            "Read {}",
            plural(content.lines().count() as u64, "line")
        ));
    }
    first_line(&output["stdout"])
}

fn parse_acp_call(id: &str, update: &Value, fallback: Option<&'static str>) -> AcpCall {
    let input = &update["rawInput"];
    let own_title = text(&update["title"]);
    let mut data = Map::new();
    data.insert("toolCallId".into(), json!(id));
    for key in ["rawInput", "rawOutput", "content", "locations"] {
        if let Some(value) = update.get(key) {
            data.insert(key.into(), value.clone());
        }
    }
    let native = native_tool_name(&data).map(ToString::to_string);
    let subagent = {
        let named = native.as_deref().map(|name| name.trim().to_lowercase());
        let titled = own_title.map(str::to_lowercase).filter(|title| {
            native.is_none() && matches!(title.as_str(), "run invoke_subagent" | "invoke_subagent")
        });
        input.is_object()
            && (titled.is_some()
                || matches!(
                    named.as_deref(),
                    Some("task" | "agent" | "subagent" | "invoke_subagent")
                ))
    };
    let described = subagent
        .then(|| text(&input["description"]).or_else(|| text(&input["Role"])))
        .flatten();
    let title = described.or(own_title);
    let command = (!subagent).then(|| acp_command(input, title)).flatten();
    let status = match update["status"].as_str() {
        Some("pending") => Some("pending"),
        Some("in_progress" | "inProgress") => Some("inProgress"),
        Some("completed") => Some("completed"),
        Some("failed") => Some("failed"),
        _ => fallback,
    };
    let protocol_kind = text(&update["kind"]);
    let image = |name: Option<&str>| {
        name.is_some_and(|name| IMAGE_TOOLS.contains(&name.trim().to_lowercase().as_str()))
    };
    let kind = if subagent {
        Some(SUBAGENT_KIND)
    } else if image(native.as_deref())
        || (native.is_none() && matches!(protocol_kind, None | Some("other")) && image(title))
    {
        Some(IMAGE_KIND)
    } else {
        protocol_kind.or_else(|| match plain(title.unwrap_or_default()).as_str() {
            "find" => Some("search"),
            "read" | "read file" => Some("read"),
            "terminal" => Some("execute"),
            _ => None,
        })
    };
    if let Some(kind) = kind {
        data.insert("kind".into(), json!(kind));
    }
    if subagent {
        data.insert("tool".into(), json!("task"));
        if let Some(prompt) = text(&input["prompt"]).or_else(|| text(&input["Prompt"])) {
            data.insert("prompt".into(), json!(prompt));
        }
    }
    if let Some(command) = &command {
        data.insert("command".into(), json!(command));
    }
    let shown_title = title
        .filter(|title| !is_generic_title(title, kind))
        .map(ToString::to_string);
    let (said, subject) = (
        content_text(&update["content"]),
        content_subject(&update["content"]),
    );
    let (place, output) = (
        location_subject(&update["locations"]),
        raw_output_detail(&update["rawOutput"]),
    );
    let seeded = title.is_some()
        || kind.is_some()
        || command.is_some()
        || place.is_some()
        || subject.is_some()
        || output.is_some();
    let detail = match (status, subagent) {
        (Some("failed"), _) => said
            .or(output)
            .or(command)
            .or(place)
            .or(subject)
            .or(shown_title.clone()),
        (_, true) => None,
        _ => command
            .or(place)
            .or(subject)
            .or(output)
            .or(shown_title.clone())
            .or(said),
    };
    let fallback_title = || {
        let generic = match acp_item_type(kind) {
            "command_execution" => "Ran command",
            "collab_agent_tool_call" => "Subagent task",
            _ => "Tool",
        };
        action_title(kind, status).unwrap_or(generic).to_string()
    };
    AcpCall {
        kind: kind.map(ToString::to_string),
        title: seeded.then(|| shown_title.unwrap_or_else(fallback_title)),
        status,
        detail,
        data,
        shown: Shown::default(),
    }
}

/// TypeScript `canonicalItemTypeFromAcpToolKind`.
fn acp_item_type(kind: Option<&str>) -> &'static str {
    match kind {
        Some("execute") => "command_execution",
        Some("edit" | "delete" | "move") => "file_change",
        Some("fetch") => "web_search",
        Some(SUBAGENT_KIND) => "collab_agent_tool_call",
        Some(IMAGE_KIND) => "image_generation",
        _ => "dynamic_tool_call",
    }
}

// ---------------------------------------------------------------------------
// Bounds
// ---------------------------------------------------------------------------

pub(crate) fn cut(value: &str, limit: usize, marker: &str) -> String {
    if value.chars().count() <= limit {
        return value.to_string();
    }
    let keep = limit.saturating_sub(marker.len());
    let mut cut: String = value.chars().take(keep).collect();
    cut.push_str(marker);
    cut
}

struct Limits {
    string: usize,
    items: usize,
    keys: usize,
}

/// Keeps a payload small enough for snapshots: the fields the cards read survive first.
pub(crate) fn bounded_data(value: &Value) -> Value {
    let size = |value: &Value| value.to_string().chars().count();
    let total = size(value);
    if total <= MAX_DATA_CHARS {
        return value.clone();
    }
    let marked = |bounded: Value| {
        let mut out = match bounded {
            Value::Object(fields) => fields,
            other => Map::from_iter([("value".to_string(), other)]),
        };
        out.insert(TRUNCATED.into(), json!(true));
        out.insert("originalJsonChars".into(), json!(total));
        Value::Object(out)
    };
    let attempts = [
        (
            6,
            Limits {
                string: MAX_STRING_CHARS,
                items: 24,
                keys: 64,
            },
        ),
        (
            4,
            Limits {
                string: 800,
                items: 12,
                keys: 32,
            },
        ),
    ];
    for (depth, limits) in attempts {
        let bounded = marked(truncated(value, &limits, depth));
        if size(&bounded) <= MAX_DATA_CHARS {
            return bounded;
        }
    }
    let mut kept = json!({ "preview": cut(&value.to_string(), MAX_STRING_CHARS, "... [truncated]") });
    // Which call it was, and that it has a result, must not get lost.
    for key in ["toolName", "toolCallId", "callID", "callId"] {
        if let Some(id) = value[key].as_str() {
            kept[key] = json!(cut(id, MAX_DETAIL_CHARS, "..."));
        }
    }
    if let Some(id) = value["item"]["id"].as_str() {
        kept["item"] = json!({ "id": cut(id, MAX_DETAIL_CHARS, "...") });
        for key in ["type", "status", "exitCode"] {
            kept["item"][key] = truncated(&value["item"][key], &Limits { string: 200, items: 0, keys: 0 }, 0);
        }
    }
    for key in ["result", "rawOutput"] {
        if !value[key].is_null() {
            kept[key] = json!({ TRUNCATED: true });
        }
    }
    marked(kept)
}

fn truncated(value: &Value, limits: &Limits, depth: usize) -> Value {
    match value {
        Value::String(text) => json!(cut(text, limits.string, "... [truncated]")),
        Value::Array(_) | Value::Object(_) if depth == 0 => json!({ TRUNCATED: true }),
        Value::Array(items) => {
            let mut kept: Vec<Value> = items
                .iter()
                .take(limits.items)
                .map(|item| truncated(item, limits, depth - 1))
                .collect();
            if items.len() > limits.items {
                let omitted = items.len() - limits.items;
                kept.push(json!({ TRUNCATED: true, "omittedItems": omitted }));
            }
            Value::Array(kept)
        }
        Value::Object(fields) => {
            let mut entries: Vec<(&String, &Value)> = fields.iter().collect();
            entries.sort_by_key(|(key, _)| {
                let rank = KEY_ORDER.iter().position(|known| known == key);
                (rank.unwrap_or(KEY_ORDER.len()), key.as_str())
            });
            let mut kept: Map<String, Value> = entries
                .iter()
                .take(limits.keys)
                .map(|(key, value)| (key.to_string(), truncated(value, limits, depth - 1)))
                .collect();
            if fields.len() > limits.keys {
                kept.insert(TRUNCATED.into(), json!(true));
                kept.insert("omittedKeys".into(), json!(fields.len() - limits.keys));
            }
            Value::Object(kept)
        }
        other => other.clone(),
    }
}

const KEY_ORDER: [&str; 32] = [
    "itemType",
    "status",
    "title",
    "detail",
    "toolName",
    "tool",
    "toolCallId",
    "callID",
    "callId",
    "command",
    "cmd",
    "input",
    "rawInput",
    "arguments",
    "args",
    "params",
    "item",
    "result",
    "rawOutput",
    "output",
    "data",
    "commandActions",
    "files",
    "changes",
    "path",
    "file",
    "filePath",
    "stdout",
    "stderr",
    "content",
    "totalFiles",
    "truncated",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_without_an_outcome_is_named_whatever_the_provider() {
        let row = |kind: &str, status: &str, data: Value| {
            (kind.to_string(), json!({ "status": status, "title": "Ran", "data": data }))
        };
        let codex = |id: &str, exit: Value| {
            json!({ "item": { "id": id, "type": "commandExecution", "command": id, "exitCode": exit } })
        };
        let open_code = |id: &str, state: Value| {
            json!({ "toolCallId": id, "tool": "bash", "input": { "command": id }, "state": state })
        };
        let rows = [
            // Claude: its result is there, or not.
            row("tool.completed", "failed", json!({ "toolCallId": "a", "toolName": "Bash", "result": { "is_error": true } })),
            row("tool.completed", "failed", json!({ "toolCallId": "b", "toolName": "Edit", "input": { "file_path": "b.rs" } })),
            // Codex: never completed, given up on, and failed by itself.
            row("tool.started", "inProgress", codex("sleep 9", Value::Null)),
            row("tool.completed", "failed", codex("make", Value::Null)),
            row("tool.completed", "failed", codex("false", json!(1))),
            // OpenCode: aborted, and refused by the tool.
            row("tool.completed", "failed", open_code("npm i", json!({ "error": "Tool execution aborted" }))),
            row("tool.completed", "failed", open_code("nope", json!({ "error": "command not found" }))),
            // Antigravity: closed without output, and with it.
            row("tool.completed", "failed", json!({ "toolCallId": "g", "command": "deploy", "rawInput": {} })),
            row("tool.completed", "failed", json!({ "toolCallId": "h", "rawOutput": { "output": "Exit code 2" } })),
            // Done, with news of its subagent later.
            row("tool.completed", "completed", json!({ "toolCallId": "i", "toolName": "Agent" })),
            row("tool.updated", "inProgress", json!({ "toolCallId": "i", "toolName": "Agent" })),
        ];
        assert_eq!(
            unsettled_calls(&rows),
            ["Edit: b.rs", "Ran: sleep 9", "Ran: make", "bash: npm i", "Ran: deploy"]
        );
    }

    #[test]
    fn a_payload_cut_to_a_preview_still_says_which_call_it_was() {
        let many: Map<String, Value> =
            (0..64).map(|n| (format!("k{n}"), json!("x".repeat(3_000)))).collect();
        let data = bounded_data(&json!({ "toolCallId": "a", "input": many, "result": { "content": "ok" } }));
        assert!(data["preview"].is_string(), "{data}");
        assert_eq!(call_id(&json!({ "data": data })), Some("a"));
        assert!(tells_outcome("tool.completed", &json!({ "status": "failed", "data": data })));
    }

    #[test]
    fn a_claude_call_and_its_result_share_one_identity() {
        let mut calls = ClaudeCalls::default();
        let call = json!({ "id": "tu", "name": "Bash", "input": { "command": "ls" } });
        let started = calls.started(&call).unwrap();
        assert_eq!(started.kind, "tool.started");
        assert_eq!(started.summary, "Command run started");
        assert_eq!(
            started.payload,
            json!({ "itemType": "command_execution", "status": "inProgress",
                "title": "Command run", "detail": "Bash: ls",
                "data": { "toolCallId": "tu", "callId": "tu", "toolName": "Bash",
                    "input": { "command": "ls" } } })
        );
        let result = json!({ "tool_use_id": "tu", "is_error": true, "content": "no such file" });
        let done = calls.finished(&result, &Value::Null).unwrap();
        assert_eq!(done.tool, "Bash");
        let done = done.row.unwrap();
        assert_eq!(done.summary, "Command run");
        assert_eq!(done.payload["status"], "failed");
        assert_eq!(done.payload["data"]["result"]["content"], "no such file");
        assert_eq!(call_id(&done.payload), Some("tu"));
        // A repeated result is not a second row.
        assert!(calls.finished(&result, &Value::Null).is_none());
        // The task list shows these.
        let todo = json!({ "id": "t", "name": "TodoWrite", "input": {} });
        assert_eq!(calls.started(&todo), None);
    }

    #[test]
    fn a_subagent_launch_names_its_receiver() {
        let mut calls = ClaudeCalls::default();
        let input = json!({ "subagent_type": "worker-high", "description": "Look", "prompt": "p" });
        let call = json!({ "id": "a", "name": "Agent", "input": input });
        let data = calls.started(&call).unwrap().payload["data"].clone();
        assert_eq!(data["receiverThreadId"], "a");
        assert_eq!(data["effort"], "high");
        assert_eq!(data["nickname"], "Look");
        let launched = json!({ "status": "async_launched" });
        let result = calls.finished(&json!({ "tool_use_id": "a" }), &launched);
        let row = result.unwrap().row.unwrap();
        assert_eq!(row.payload["data"]["background"], true);
        let ended = calls.agent_finished("a", "stopped").unwrap();
        assert_eq!(ended.kind, "tool.updated");
        assert_eq!(
            ended.payload["data"]["agentStates"]["a"]["status"],
            "stopped"
        );
        assert_eq!(calls.agent_finished("a", "stopped"), None);
    }

    #[test]
    fn codex_items_keep_the_typescript_titles() {
        let shown = |item: Value| {
            let row = codex_row(true, &json!({ "item": item }))?;
            Some((row.summary, row.payload["detail"].clone()))
        };
        let command = json!({ "type": "commandExecution", "id": "c", "command": "ls" });
        assert_eq!(shown(command).unwrap(), ("Ran command".into(), json!("ls")));
        let tool = json!({ "type": "mcpToolCall", "tool": "search",
            "appContext": { "appName": "Drive" } });
        assert_eq!(shown(tool).unwrap().0, "search in Drive");
        assert_eq!(shown(json!({ "type": "agentMessage", "text": "hi" })), None);
        let agent = json!({ "type": "subAgentActivity", "agentThreadId": "t", "kind": "completed",
            "agentPath": "/root/fixer" });
        let row = codex_row(true, &json!({ "item": agent })).unwrap();
        let item = &row.payload["data"]["item"];
        assert_eq!(item["receiverAgents"][0]["agentNickname"], "fixer");
        assert_eq!(item["agentsStates"]["t"]["status"], "completed");
    }

    #[test]
    fn sparse_acp_updates_build_on_the_call() {
        let mut calls = AcpCalls::default();
        let start = Instant::now();
        let call = json!({ "sessionUpdate": "tool_call", "toolCallId": "1", "title": "Read file",
            "kind": "read", "locations": [{ "path": "a.rs", "line": 3 }] });
        let row = calls.on_update(&call, start).unwrap();
        assert_eq!(
            (row.kind, row.summary.as_str()),
            ("tool.started", "Reading started")
        );
        assert_eq!(row.payload["detail"], "a.rs:3");
        let running = json!({ "toolCallId": "1", "status": "in_progress" });
        let row = calls.on_update(&running, start).unwrap();
        assert_eq!(row.kind, "tool.updated");
        assert_eq!(calls.on_update(&running, start), None);
        let more = json!({ "toolCallId": "1", "content": [] });
        assert_eq!(calls.on_update(&more, start), None);
        assert!(calls.on_update(&more, start + UPDATE_INTERVAL).is_some());
        let done = json!({ "toolCallId": "1", "status": "completed",
            "rawOutput": { "content": "x\ny" } });
        let row = calls.on_update(&done, start).unwrap();
        assert_eq!(row.kind, "tool.completed");
        assert_eq!(row.payload["data"]["locations"][0]["path"], "a.rs");
        assert_eq!(row.payload["detail"], "Read 2 lines");
    }

    #[test]
    fn an_acp_subagent_stays_one_through_generic_updates() {
        let mut calls = AcpCalls::default();
        let call = json!({ "sessionUpdate": "tool_call", "toolCallId": "1", "title": "Task: Look",
            "kind": "other", "rawInput": { "_toolName": "task", "description": "Look",
                "prompt": "p" } });
        let row = calls.on_update(&call, Instant::now()).unwrap();
        assert_eq!(row.payload["itemType"], "collab_agent_tool_call");
        assert_eq!(row.payload["data"]["prompt"], "p");
        let done = json!({ "toolCallId": "1", "kind": "other", "status": "completed" });
        let row = calls.on_update(&done, Instant::now()).unwrap();
        assert_eq!(row.payload["itemType"], "collab_agent_tool_call");
        assert_eq!(row.summary, "Look");
    }

    #[test]
    fn a_turn_that_ends_closes_its_open_calls() {
        let mut calls = ClaudeCalls::default();
        calls.started(&json!({ "id": "a", "name": "Agent", "input": {} }));
        let rows = calls.close(false);
        assert_eq!(rows[0].payload["status"], "failed");
        assert_eq!(
            rows[0].payload["data"]["agentStates"]["a"]["status"],
            "stopped"
        );
        assert!(calls.close(true).is_empty());
    }

    #[test]
    fn a_generated_image_is_stored_as_a_path() {
        let item = json!({ "type": "imageGeneration", "id": "i", "result": "base64",
            "savedPath": "/h/a b.png" });
        let row = codex_row(true, &json!({ "item": item })).unwrap();
        assert_eq!(
            row.payload["data"],
            json!({ "kind": "codex.generated_image", "path": "/h/a b.png", "callId": "i" })
        );
        let paths = ["/h/a b.png".to_string(), "/h/c.png".to_string()];
        assert_eq!(
            generated_images_markdown(&paths, "see /h/c.png").unwrap(),
            "![Generated image](</h/a b.png>)"
        );
        assert_eq!(generated_images_markdown(&paths[1..], "/h/c.png"), None);
    }

    #[test]
    fn large_data_keeps_what_the_cards_read() {
        let small = json!({ "command": "ls" });
        assert_eq!(bounded_data(&small), small);
        let large =
            json!({ "aaa": vec!["x"; 5_000], "command": "ls", "output": "y".repeat(30_000) });
        let bounded = bounded_data(&large);
        assert!(bounded.to_string().len() <= MAX_DATA_CHARS);
        assert_eq!(bounded["command"], "ls");
        assert_eq!(bounded[TRUNCATED], true);
        assert!(bounded["output"].as_str().unwrap().ends_with("[truncated]"));
    }
}
