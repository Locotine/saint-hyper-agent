//! Thread read tools (TypeScript `agentGateway/threadReadTools.ts` and `threadSummary.ts`): an
//! agent learns who it is, which projects exist, and which threads match a filter.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Value};

use super::automation_tools::db_read;
use super::tool_input::{read_bool, read_number, read_string};
use super::{GatewayCaller, GatewayTool, ToolFailure};
use crate::provider_instances::PROVIDER_KINDS;
use crate::AppState;

const DEFINITIONS: &str = include_str!("thread_read_tools.json");
const LIST_PROJECTS_LIMIT: usize = 20;
const LIST_THREADS_DEFAULT_LIMIT: f64 = 50.0;
const LIST_THREADS_MAX_LIMIT: f64 = 200.0;
const READ_THREAD_DEFAULT_MESSAGE_LIMIT: f64 = 20.0;
const READ_THREAD_MAX_MESSAGE_LIMIT: f64 = 100.0;
const READ_THREAD_DEFAULT_MESSAGE_CHARS: f64 = 1500.0;
const READ_THREAD_MAX_MESSAGE_CHARS: f64 = 20_000.0;
const WAIT_THREAD_SUMMARY_MAX_CHARS: usize = 2_000;
/// TypeScript `SAINT_GATEWAY_MAX_THREADS_PER_OPERATION`.
const MAX_THREADS_PER_OPERATION: usize = 20;
/// TypeScript `SAINT_GATEWAY_MAX_WAIT_MS`.
const MAX_WAIT_MS: u64 = 60_000;
const DEFAULT_WAIT_MS: u64 = 30_000;
type ToolResult = Result<Value, ToolFailure>;

pub(super) fn tools() -> Vec<GatewayTool> {
    super::load_tools(DEFINITIONS, super::ToolGroup::ThreadRead)
}

pub(super) async fn call(
    state: &Arc<AppState>,
    caller: &GatewayCaller,
    name: &str,
    args: &Value,
) -> ToolResult {
    match name {
        "saint_context" => context(state, caller),
        "saint_capabilities" => capabilities(state, caller, args).await,
        "saint_list_projects" => list_projects(state, caller, args),
        "saint_list_threads" => list_threads(state, caller, args),
        "saint_read_thread" => read_thread(state, args),
        "saint_wait_for_threads" => wait_for_threads(state, caller, args).await,
        _ => Err(format!("Unknown tool \"{name}\".").into()),
    }
}

/// TypeScript `deriveAgentThreadStatus`: pending gates win over turn state.
pub(crate) fn derive_agent_thread_status(thread: &Value) -> &'static str {
    if thread["hasPendingApprovals"] == true {
        return "waiting-for-approval";
    }
    if thread["hasPendingUserInput"] == true {
        return "waiting-for-user-input";
    }
    let session = thread["session"]["status"].as_str();
    let turn = thread["latestTurn"]["state"].as_str();
    if turn == Some("running") || matches!(session, Some("running" | "starting")) {
        return "working";
    }
    if turn == Some("error") || session == Some("error") {
        return "error";
    }
    if turn == Some("interrupted") {
        return "interrupted";
    }
    "idle"
}

/// TypeScript `summarizeThreadShell`.
pub(crate) fn summarize_thread_shell(thread: &Value, caller_thread_id: &str) -> Value {
    let or_null = |value: &Value| {
        if value.is_null() {
            Value::Null
        } else {
            value.clone()
        }
    };
    json!({
        "threadId": thread["id"],
        "projectId": thread["projectId"],
        "title": thread["title"],
        "provider": thread["modelSelection"]["provider"],
        "model": thread["modelSelection"]["model"],
        "status": derive_agent_thread_status(thread),
        "parentThreadId": or_null(&thread["parentThreadId"]),
        "creationSource": or_null(&thread["creationSource"]),
        "envMode": thread["envMode"].as_str().unwrap_or("local"),
        "branch": or_null(&thread["branch"]),
        "worktreePath": or_null(&thread["worktreePath"]),
        "archived": !thread["archivedAt"].is_null(),
        "isSelf": thread["id"] == caller_thread_id,
        "updatedAt": thread["updatedAt"],
    })
}

fn context(state: &Arc<AppState>, caller: &GatewayCaller) -> ToolResult {
    let shell = super::require_thread_shell(state, &caller.thread_id)?;
    let turn_id = if shell["latestTurn"]["state"] == "running" {
        shell["latestTurn"]["turnId"].clone()
    } else {
        Value::Null
    };
    let capabilities = super::caller_capabilities(state, caller);
    let has = |cap: &str| capabilities.contains(&cap);
    let active = !turn_id.is_null();
    let mut result = json!({
        "harness": {
            "name": "Saint",
            "policyVersion": crate::harness_policy::SAINT_HARNESS_POLICY_VERSION,
        },
        "caller": {
            "threadId": shell["id"],
            "turnId": turn_id,
            "provider": shell["modelSelection"]["provider"],
            "projectId": shell["projectId"],
        },
        "capabilities": {
            "threadRead": has("thread:read"),
            "threadCreate": active && has("thread:write"),
            "threadWait": has("thread:read"),
            "diagnostics": has("diagnostics:read"),
            "automations": active && has("automation:write"),
        },
    });
    if let Some(pressure) = super::context_pressure::thread_context_pressure(state, caller) {
        result["contextPressure"] = pressure;
    }
    Ok(result)
}

/// TypeScript `workspaceRootsEqual` for the comparisons here: the same folder, ignoring a
/// trailing separator, and case on Windows.
fn same_root(a: &str, b: &str) -> bool {
    let trim = |path: &str| path.trim().trim_end_matches(['/', '\\']).to_string();
    let (a, b) = (trim(a), trim(b));
    if cfg!(windows) {
        a.eq_ignore_ascii_case(&b)
    } else {
        a == b
    }
}

/// TypeScript `isOrdinaryProjectRow`: neither a managed container (its kind says so) nor the
/// legacy Home chat container.
pub(crate) fn is_ordinary_project(state: &AppState, project: &Value) -> bool {
    if project["kind"].as_str().unwrap_or("project") != "project" {
        return false;
    }
    let root = project["workspaceRoot"].as_str().unwrap_or_default();
    let home = state.config.home_dir.to_string_lossy();
    let chat = state.config.chat_workspace_root.to_string_lossy();
    let legacy_home_chat = project["title"] == "Home"
        && !home.trim().is_empty()
        && (same_root(root, &chat) || same_root(root, &home));
    !legacy_home_chat
}

pub(super) fn snapshot(state: &AppState) -> Result<Value, ToolFailure> {
    crate::rpc::orchestration::build_snapshot(state, true)
        .map(super::scoped_snapshot)
        .map_err(|error| ToolFailure::Text(error.message))
}

/// `saint_capabilities`: the targets a thread can be created on, read in the caller's workspace.
/// All providers come as a summary; one provider by name comes with its live catalog and target
/// construction guidance, as TypeScript gave for every provider at once.
async fn capabilities(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let provider = read_string(args, "provider", false)?;
    if provider.as_deref().is_some_and(|p| !PROVIDER_KINDS.contains(&p)) {
        return Err(format!(
            "Argument \"provider\" must be one of: {}.",
            PROVIDER_KINDS.join(", ")
        )
        .into());
    }
    let shell = super::require_thread_shell(state, &caller.thread_id)?;
    let project_id = shell["projectId"].as_str().unwrap_or_default();
    let project = super::visible_project(state, project_id)?
        .ok_or_else(|| ToolFailure::from(format!("Project \"{project_id}\" was not found.")))?;
    let cwd = project["workspaceRoot"].as_str();
    let limits = json!({
        "maxThreadsPerOperation": MAX_THREADS_PER_OPERATION,
        "maxWaitMs": MAX_WAIT_MS,
        "oneCreationPlanPerActiveTurn": true,
    });
    let Some(provider) = provider else {
        let catalogs = super::target::load_provider_catalogs(state, cwd).await;
        return Ok(json!({
            "providers": catalogs.iter().map(super::target::target_summary).collect::<Vec<_>>(),
            "limits": limits,
            "next": "A target is {provider, model: slug, options}. Pick options from that model's own list and keep each value's type. Pass provider for one provider's full catalog.",
        }));
    };
    let availabilities = super::target::load_provider_availabilities(state).await;
    let availability = availabilities.get(provider.as_str());
    let catalogs =
        [super::target::load_provider_catalog(state, &provider, availability, None, cwd).await];
    let mut construction = serde_json::Map::new();
    for catalog in &catalogs {
        construction.insert(
            catalog.provider.clone(),
            super::target::target_option_guidance(catalog),
        );
    }
    Ok(json!({
        "targetConstruction": construction,
        "providers": catalogs.iter().map(super::target::ProviderCatalog::to_json).collect::<Vec<_>>(),
        "limits": limits,
    }))
}

/// The caller's project, then the others by their latest thread. Only the first
/// `LIST_PROJECTS_LIMIT` unless a title or path is searched for: the full list of a long-time
/// user costs thousands of tokens on every call.
fn list_projects(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let search = read_string(args, "search", false)?.map(|text| text.to_lowercase());
    let snapshot = snapshot(state)?;
    let mut own = "";
    let mut used: HashMap<&str, &str> = HashMap::new();
    for thread in snapshot["threads"].as_array().into_iter().flatten() {
        let project = thread["projectId"].as_str().unwrap_or_default();
        if thread["id"] == caller.thread_id.as_str() {
            own = project;
        }
        let at = used.entry(project).or_default();
        *at = (*at).max(thread["updatedAt"].as_str().unwrap_or_default());
    }
    let matches = |project: &Value| {
        search.as_ref().map_or(true, |search| {
            ["title", "workspaceRoot"].iter().any(|key| {
                let text = project[*key].as_str().unwrap_or_default();
                text.to_lowercase().contains(search.as_str())
            })
        })
    };
    let mut projects: Vec<&Value> = snapshot["projects"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|project| is_ordinary_project(state, project) && matches(project))
        .collect();
    projects.sort_by_key(|project| {
        let id = project["id"].as_str().unwrap_or_default();
        let at = used.get(id).copied().unwrap_or_default();
        std::cmp::Reverse((id == own, project["isPinned"] == true, at))
    });
    let limit = if search.is_some() { usize::MAX } else { LIST_PROJECTS_LIMIT };
    let omitted = projects.len().saturating_sub(limit);
    let listed: Vec<Value> = projects
        .into_iter()
        .take(limit)
        .map(|project| {
            let mut entry = json!({
                "projectId": project["id"],
                "title": project["title"],
                "workspaceRoot": project["workspaceRoot"],
            });
            if project["isPinned"] == true {
                entry["isPinned"] = json!(true);
            }
            entry
        })
        .collect();
    let mut out = json!({ "projects": listed });
    if omitted > 0 {
        out["omitted"] = json!(omitted);
        out["hint"] = json!("Less recently used projects are left out; pass search to find one.");
    }
    Ok(out)
}

/// TypeScript `readIsoTimestampArg`: any timestamp `Date.parse` reads, normalized to ISO.
fn read_iso_timestamp(args: &Value, name: &str) -> Result<Option<String>, ToolFailure> {
    let Some(raw) = read_string(args, name, false)? else {
        return Ok(None);
    };
    chrono::DateTime::parse_from_rfc3339(&raw)
        .map(|t| {
            Some(
                t.with_timezone(&chrono::Utc)
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            )
        })
        .map_err(|_| format!("Argument \"{name}\" must be a valid ISO timestamp.").into())
}

fn list_threads(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let project_id = read_string(args, "projectId", false)?;
    let parent_thread_id = read_string(args, "parentThreadId", false)?;
    let provider = read_string(args, "provider", false)?;
    let model = read_string(args, "model", false)?;
    let status = read_string(args, "status", false)?;
    let title_contains = read_string(args, "titleContains", false)?.map(|t| t.to_lowercase());
    let creation_source = read_string(args, "creationSource", false)?;
    let updated_after = read_iso_timestamp(args, "updatedAfter")?;
    let updated_before = read_iso_timestamp(args, "updatedBefore")?;
    let include_archived = read_bool(args, "includeArchived")?.unwrap_or(false);
    let limit = read_number(args, "limit")?
        .unwrap_or(LIST_THREADS_DEFAULT_LIMIT)
        .clamp(1.0, LIST_THREADS_MAX_LIMIT);
    let snapshot = snapshot(state)?;
    let text = |thread: &Value, key: &str| thread[key].as_str().unwrap_or_default().to_string();
    let mut matching: Vec<&Value> = snapshot["threads"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| {
            project_id
                .as_ref()
                .map_or(true, |p| t["projectId"] == p.as_str())
        })
        .filter(|t| {
            parent_thread_id
                .as_ref()
                .map_or(true, |p| t["parentThreadId"] == p.as_str())
        })
        .filter(|t| {
            provider
                .as_ref()
                .map_or(true, |p| t["modelSelection"]["provider"] == p.as_str())
        })
        .filter(|t| {
            model
                .as_ref()
                .map_or(true, |m| t["modelSelection"]["model"] == m.as_str())
        })
        .filter(|t| {
            status
                .as_ref()
                .map_or(true, |s| derive_agent_thread_status(t) == s)
        })
        .filter(|t| {
            title_contains
                .as_ref()
                .map_or(true, |q| text(t, "title").to_lowercase().contains(q))
        })
        .filter(|t| {
            creation_source
                .as_ref()
                .map_or(true, |c| t["creationSource"] == c.as_str())
        })
        .filter(|t| {
            updated_after
                .as_ref()
                .map_or(true, |a| text(t, "updatedAt") >= *a)
        })
        .filter(|t| {
            updated_before
                .as_ref()
                .map_or(true, |b| text(t, "updatedAt") <= *b)
        })
        .filter(|t| include_archived || t["archivedAt"].is_null())
        .collect();
    // Newest first; equal times keep snapshot order, as the TypeScript comparator does.
    matching.sort_by_key(|t| std::cmp::Reverse(text(t, "updatedAt")));
    let threads: Vec<Value> = matching
        .iter()
        .take(limit as usize)
        .map(|thread| summarize_thread_shell(thread, &caller.thread_id))
        .collect();
    Ok(json!({ "threads": threads, "totalMatching": matching.len() }))
}

/// A message's text as JavaScript measures and slices it: UTF-16 code units.
struct Utf16Text(Vec<u16>);

impl Utf16Text {
    fn new(text: &str) -> Self {
        Self(text.encode_utf16().collect())
    }
    fn len(&self) -> usize {
        self.0.len()
    }
    fn slice(&self, start: usize, end: usize) -> String {
        String::from_utf16_lossy(&self.0[start.min(self.len())..end.min(self.len())])
    }
    /// TypeScript `splitsSurrogatePair`.
    fn splits_pair(&self, offset: usize) -> bool {
        offset > 0
            && offset < self.len()
            && (0xd800..=0xdbff).contains(&self.0[offset - 1])
            && (0xdc00..=0xdfff).contains(&self.0[offset])
    }
}

/// TypeScript `boundedInteger`.
fn bounded_integer(value: Option<f64>, fallback: f64, min: f64, max: f64) -> f64 {
    value.unwrap_or(fallback).trunc().min(max).max(min)
}

/// TypeScript `threadMessageVersion`.
fn message_version(message: &Value) -> String {
    let text = Utf16Text::new(message["text"].as_str().unwrap_or_default());
    format!(
        "{}:{}",
        message["updatedAt"].as_str().unwrap_or_default(),
        text.len()
    )
}

/// TypeScript `summarizeMessage`.
fn summarize_message(message: &Value, index: usize, text: String, truncated: bool) -> Value {
    let mut summary = json!({
        "index": index,
        "messageId": message["id"],
        "messageVersion": message_version(message),
        "role": message["role"],
        "text": text,
        "truncated": truncated,
    });
    if let Some(origin) = message.get("dispatchOrigin").filter(|v| !v.is_null()) {
        summary["dispatchOrigin"] = origin.clone();
    }
    summary["createdAt"] = message["createdAt"].clone();
    summary
}

/// TypeScript `paginateSingleMessage`, after `readMessageCoordinates` checked the arguments.
fn read_one_message(
    messages: &[Value],
    index: usize,
    offset: usize,
    message_id: &str,
    version: &str,
    max_chars: usize,
) -> Result<Value, String> {
    let message = &messages[index];
    let text = Utf16Text::new(message["text"].as_str().unwrap_or_default());
    let total = text.len();
    let actual_id = message["id"].as_str().unwrap_or_default();
    if actual_id != message_id {
        return Err(format!("Message index {index} now identifies message \"{actual_id}\"; expected \"{message_id}\". Re-read the thread before continuing."));
    }
    let current = message_version(message);
    if current != version {
        return Err(format!("Message {index} changed since version \"{version}\" (current version \"{current}\"). Re-read the thread before continuing."));
    }
    if message["streaming"] == true {
        return Err(format!(
            "Message {index} is still streaming. Retry after it settles to read it losslessly."
        ));
    }
    if offset > 0 && offset >= total {
        return Err(format!("Message offset {offset} is no longer valid for message {index} (current length {total}). Re-read the message from offset 0."));
    }
    if text.splits_pair(offset) {
        return Err(format!("Message offset {offset} splits a Unicode character in message {index}. Re-read from the previous reported boundary."));
    }
    let requested_end = (offset + max_chars).min(total);
    let end = if text.splits_pair(requested_end) {
        requested_end - 1
    } else {
        requested_end
    };
    let next = (end < total).then_some(end);
    let mut page = json!({
        "index": index,
        "messageId": message["id"],
        "messageVersion": current,
        "offsetChars": offset,
        "endOffsetChars": end,
        "totalChars": total,
    });
    if let Some(next) = next {
        page["nextOffsetChars"] = json!(next);
    }
    Ok(json!({
        "messages": [summarize_message(message, index, text.slice(offset, end), next.is_some())],
        "totalMessages": messages.len(),
        "effectiveMessageLimit": 1,
        "effectiveMaxMessageChars": max_chars,
        "messagePage": page,
    }))
}

/// TypeScript `paginateThreadMessages`: newest-first pages, or one message read losslessly.
fn paginate_messages(messages: &[Value], args: &Value) -> Result<Value, ToolFailure> {
    let cursor = read_string(args, "cursor", false)?;
    let limit = bounded_integer(
        read_number(args, "messageLimit")?,
        READ_THREAD_DEFAULT_MESSAGE_LIMIT,
        1.0,
        READ_THREAD_MAX_MESSAGE_LIMIT,
    ) as usize;
    let max_chars = bounded_integer(
        read_number(args, "maxMessageChars")?,
        READ_THREAD_DEFAULT_MESSAGE_CHARS,
        50.0,
        READ_THREAD_MAX_MESSAGE_CHARS,
    ) as usize;
    let index = read_number(args, "messageIndex")?;
    let offset = read_number(args, "messageOffsetChars")?;
    let message_id = read_string(args, "messageId", false)?;
    let version = read_string(args, "messageVersion", false)?;
    let total = messages.len();
    let Some(index) = index else {
        for (value, name) in [
            (offset.is_some(), "messageOffsetChars"),
            (message_id.is_some(), "messageId"),
            (version.is_some(), "messageVersion"),
        ] {
            if value {
                return Err(format!("\"{name}\" requires \"messageIndex\".").into());
            }
        }
        let end = match cursor.as_deref().and_then(parse_js_int) {
            Some(parsed) => parsed.clamp(0, total as i64) as usize,
            None => total,
        };
        let start = end.saturating_sub(limit);
        let page: Vec<Value> = messages[start..end]
            .iter()
            .enumerate()
            .map(|(offset, message)| {
                let text = Utf16Text::new(message["text"].as_str().unwrap_or_default());
                let (shown, truncated) = if text.len() <= max_chars {
                    (
                        message["text"].as_str().unwrap_or_default().to_string(),
                        false,
                    )
                } else {
                    (
                        format!(
                            "{}\n[... truncated {} chars]",
                            text.slice(0, max_chars),
                            text.len() - max_chars
                        ),
                        true,
                    )
                };
                summarize_message(message, start + offset, shown, truncated)
            })
            .collect();
        let mut result = json!({
            "messages": page,
            "totalMessages": total,
            "effectiveMessageLimit": limit,
            "effectiveMaxMessageChars": max_chars,
        });
        if start > 0 {
            result["nextCursor"] = json!(start.to_string());
        }
        return Ok(result);
    };
    if cursor.is_some() {
        return Err("\"cursor\" cannot be combined with \"messageIndex\".".into());
    }
    if index.fract() != 0.0 || index < 0.0 {
        return Err("\"messageIndex\" must be a non-negative integer.".into());
    }
    let Some(message_id) = message_id else {
        return Err("\"messageId\" is required with \"messageIndex\".".into());
    };
    let Some(version) = version else {
        return Err("\"messageVersion\" is required with \"messageIndex\".".into());
    };
    let index = index as usize;
    if index >= total {
        return Err(format!("Message index {index} is no longer available (thread currently has {total} messages). Re-read the thread before continuing.").into());
    }
    if offset.is_some_and(|o| o.fract() != 0.0 || o < 0.0) {
        return Err("\"messageOffsetChars\" must be a non-negative integer.".into());
    }
    read_one_message(
        messages,
        index,
        offset.unwrap_or(0.0) as usize,
        &message_id,
        &version,
        max_chars,
    )
    .map_err(ToolFailure::Text)
}

/// JavaScript `Number.parseInt(text, 10)`: optional sign and leading digits.
fn parse_js_int(text: &str) -> Option<i64> {
    let trimmed = text.trim_start();
    let (sign, digits) = match trimmed.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    let digits: String = digits.chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<i64>().ok().map(|n| sign * n)
}

/// TypeScript `saint_read_thread`.
fn read_thread(state: &Arc<AppState>, args: &Value) -> ToolResult {
    let thread_id = super::tool_input::required_string(args, "threadId")?;
    // The lock is released first: whose thread it is, is read from the database too.
    let thread = db_read(state, |db| db.get_thread_json(&thread_id))?
        .filter(|_| super::thread_visible(state, &thread_id))
        .ok_or_else(|| ToolFailure::Text(format!("Thread \"{thread_id}\" was not found.")))?;
    summarize_thread_detail(&thread, args)
}

/// TypeScript `summarizeThreadDetail`: the thread with one page of its messages, as the paging
/// arguments in `args` select.
pub(super) fn summarize_thread_detail(thread: &Value, args: &Value) -> ToolResult {
    let messages = thread["messages"].as_array().cloned().unwrap_or_default();
    let page = paginate_messages(&messages, args)?;
    let or_null = |value: &Value| {
        if value.is_null() {
            Value::Null
        } else {
            value.clone()
        }
    };
    let goal = thread["goal"]
        .as_str()
        .map(str::trim)
        .filter(|g| !g.is_empty())
        .map_or(Value::Null, |g| json!(g));
    let mut detail = json!({
        "threadId": thread["id"],
        "projectId": thread["projectId"],
        "title": thread["title"],
        "goal": goal,
        "provider": thread["modelSelection"]["provider"],
        "model": thread["modelSelection"]["model"],
        "status": derive_agent_thread_status(thread),
        "sessionStatus": or_null(&thread["session"]["status"]),
        "latestTurnState": or_null(&thread["latestTurn"]["state"]),
        "parentThreadId": or_null(&thread["parentThreadId"]),
        "creationSource": or_null(&thread["creationSource"]),
        "envMode": thread["envMode"].as_str().unwrap_or("local"),
        "branch": or_null(&thread["branch"]),
        "worktreePath": or_null(&thread["worktreePath"]),
        "archived": !thread["archivedAt"].is_null(),
        "lastError": or_null(&thread["session"]["lastError"]),
        "createdAt": thread["createdAt"],
        "updatedAt": thread["updatedAt"],
        "messages": page["messages"],
        "totalMessages": page["totalMessages"],
        "effectiveMessageLimit": page["effectiveMessageLimit"],
        "effectiveMaxMessageChars": page["effectiveMaxMessageChars"],
    });
    for key in ["nextCursor", "messagePage"] {
        if let Some(value) = page.get(key) {
            detail[key] = value.clone();
        }
    }
    Ok(detail)
}

/// TypeScript `summarizeWaitThreadText`: at most 2,000 UTF-16 units, marker included.
pub(super) fn summarize_wait_text(text: Option<&str>) -> (Value, bool) {
    let Some(text) = text else {
        return (Value::Null, false);
    };
    let units = Utf16Text::new(text);
    if units.len() <= WAIT_THREAD_SUMMARY_MAX_CHARS {
        return (json!(text), false);
    }
    let mut retained = WAIT_THREAD_SUMMARY_MAX_CHARS;
    for _ in 0..3 {
        let marker = format!("\n[... truncated {} chars]", units.len() - retained);
        retained = WAIT_THREAD_SUMMARY_MAX_CHARS.saturating_sub(marker.encode_utf16().count());
    }
    let marker = format!("\n[... truncated {} chars]", units.len() - retained);
    (json!(format!("{}{marker}", units.slice(0, retained))), true)
}

/// Thread ids, optional pinned turn per thread, and timeout.
type WaitInput = (Vec<String>, Option<Vec<Option<String>>>, Option<u64>);

/// TypeScript `decodeWaitForThreadsInput` (`SaintWaitForThreadsInput`).
fn decode_wait_input(args: &Value) -> Result<WaitInput, String> {
    let invalid = |why: &str| format!("Invalid Saint wait request: {why}");
    if let Some(extra) = args.as_object().and_then(|o| {
        o.keys()
            .find(|k| !matches!(k.as_str(), "threadIds" | "runIds" | "timeoutMs"))
    }) {
        return Err(invalid(&format!("[\"{extra}\"]: unexpected property")));
    }
    let ids = args["threadIds"]
        .as_array()
        .ok_or_else(|| invalid("[\"threadIds\"]: expected an array"))?;
    if ids.is_empty() || ids.len() > MAX_THREADS_PER_OPERATION {
        return Err(invalid(&format!(
            "[\"threadIds\"]: expected 1 to {MAX_THREADS_PER_OPERATION} items"
        )));
    }
    let thread_ids = ids
        .iter()
        .map(|id| {
            id.as_str()
                .filter(|s| !s.trim().is_empty())
                .map(ToString::to_string)
        })
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| invalid("[\"threadIds\"]: expected non-empty strings"))?;
    let run_ids = match &args["runIds"] {
        Value::Null => None,
        Value::Array(items) if items.len() <= MAX_THREADS_PER_OPERATION => Some(
            items
                .iter()
                .map(|item| match item {
                    Value::Null => Ok(None),
                    Value::String(s) if !s.trim().is_empty() => Ok(Some(s.clone())),
                    _ => Err(invalid("[\"runIds\"]: expected non-empty strings or null")),
                })
                .collect::<Result<Vec<_>, _>>()?,
        ),
        _ => {
            return Err(invalid(&format!(
                "[\"runIds\"]: expected an array of at most {MAX_THREADS_PER_OPERATION} items"
            )))
        }
    };
    let timeout = match &args["timeoutMs"] {
        Value::Null => None,
        Value::Number(n) => match n.as_f64() {
            Some(v) if v.fract() == 0.0 && (0.0..=MAX_WAIT_MS as f64).contains(&v) => {
                Some(v as u64)
            }
            _ => {
                return Err(invalid(&format!(
                    "[\"timeoutMs\"]: expected an integer from 0 to {MAX_WAIT_MS}"
                )))
            }
        },
        _ => return Err(invalid("[\"timeoutMs\"]: expected an integer")),
    };
    Ok((thread_ids, run_ids, timeout))
}

fn thread_not_found(thread_id: &str) -> ToolFailure {
    ToolFailure::Gateway(super::GatewayError::new(
        "thread_not_found",
        format!("Thread \"{thread_id}\" was not found."),
        None,
    ))
}

/// One thread the caller waits on: the turn it pinned, and that turn's state when pinned.
struct Pin {
    thread_id: String,
    run_id: Option<String>,
    initial: String,
}

/// TypeScript `saint_wait_for_threads`: polls until every pinned turn settles or the time is up,
/// then reports each turn with its last assistant message.
async fn wait_for_threads(
    state: &Arc<AppState>,
    caller: &GatewayCaller,
    args: &Value,
) -> ToolResult {
    let (thread_ids, run_ids, timeout) = decode_wait_input(args).map_err(ToolFailure::Text)?;
    if run_ids
        .as_ref()
        .is_some_and(|ids| ids.len() != thread_ids.len())
    {
        return Err("Argument \"runIds\" must have the same length as \"threadIds\".".into());
    }
    let deadline = std::time::Instant::now()
        + std::time::Duration::from_millis(timeout.unwrap_or(DEFAULT_WAIT_MS));
    let mut pins = Vec::new();
    for (index, thread_id) in thread_ids.iter().enumerate() {
        let shell = db_read(state, |db| db.get_thread_shell_json(thread_id))?
            .filter(|_| super::thread_visible(state, thread_id))
            .ok_or_else(|| thread_not_found(thread_id))?;
        let latest = &shell["latestTurn"];
        let run_id = run_ids
            .as_ref()
            .and_then(|ids| ids[index].clone())
            .or_else(|| latest["turnId"].as_str().map(ToString::to_string));
        let initial = match (&run_id, latest["turnId"].as_str()) {
            (Some(run), Some(latest_id)) if run == latest_id => {
                latest["state"].as_str().unwrap_or("pending").to_string()
            }
            _ => "pending".to_string(),
        };
        pins.push(Pin {
            thread_id: thread_id.clone(),
            run_id,
            initial,
        });
    }
    let read_states = || -> Result<Vec<(String, bool)>, ToolFailure> {
        let mut states = Vec::new();
        for pin in &pins {
            if db_read(state, |db| db.get_thread_shell_json(&pin.thread_id))?.is_none() {
                return Err(thread_not_found(&pin.thread_id));
            }
            let current = match &pin.run_id {
                None => "idle".to_string(),
                Some(run) => db_read(state, |db| db.projection_turn_state(&pin.thread_id, run))?
                    .unwrap_or_else(|| pin.initial.clone()),
            };
            let terminal = matches!(
                current.as_str(),
                "idle" | "completed" | "error" | "interrupted"
            );
            states.push((current, terminal));
        }
        Ok(states)
    };
    let mut states = read_states()?;
    let mut delay = 200u64;
    while states.iter().any(|(_, terminal)| !terminal) && std::time::Instant::now() < deadline {
        let left = deadline
            .saturating_duration_since(std::time::Instant::now())
            .as_millis() as u64;
        tokio::time::sleep(std::time::Duration::from_millis(delay.min(left.max(1)))).await;
        states = read_states()?;
        delay = 1_000.min((delay as f64 * 1.5).ceil() as u64);
    }
    let timed_out = states.iter().any(|(_, terminal)| !terminal);
    let mut threads = Vec::new();
    for (pin, (current, terminal)) in pins.iter().zip(&states) {
        let mut entry = json!({
            "threadId": pin.thread_id,
            "runId": pin.run_id,
            "state": current,
            "terminal": terminal,
            "timedOut": !terminal && timed_out,
            "summary": Value::Null,
            "summaryTruncated": false,
            "error": Value::Null,
            "readThread": { "tool": "saint_read_thread", "arguments": { "threadId": pin.thread_id } },
        });
        if let (true, Some(run)) = (*terminal, pin.run_id.as_deref()) {
            let detail = db_read(state, |db| db.get_thread_json(&pin.thread_id))?
                .filter(|_| super::thread_visible(state, &pin.thread_id))
                .ok_or_else(|| thread_not_found(&pin.thread_id))?;
            let assistant = detail["messages"].as_array().and_then(|messages| {
                messages
                    .iter()
                    .rev()
                    .find(|m| m["role"] == "assistant" && m["turnId"] == run)
            });
            let (summary, truncated) =
                summarize_wait_text(assistant.and_then(|m| m["text"].as_str()));
            entry["timedOut"] = json!(false);
            entry["summary"] = summary;
            entry["summaryTruncated"] = json!(truncated);
            if current == "error" {
                entry["error"] = json!(detail["session"]["lastError"]
                    .as_str()
                    .unwrap_or("Turn failed."));
            }
        }
        threads.push(entry);
    }
    Ok(json!({
        "callerThreadId": caller.thread_id,
        "runIds": pins.iter().map(|pin| json!(pin.run_id)).collect::<Vec<_>>(),
        "allTerminal": states.iter().all(|(_, terminal)| *terminal),
        "timedOut": timed_out,
        "threads": threads,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_gateway;
    use crate::rpc::features::tests::test_state;

    fn body(result: &Value) -> Value {
        assert_ne!(result["isError"], true, "{result}");
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn an_agent_sees_its_context_projects_and_matching_threads() {
        let (state, tmp) = test_state();
        let now = crate::rpc::features::now_iso();
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            let chat = state
                .config
                .chat_workspace_root
                .to_string_lossy()
                .to_string();
            for (id, title, root) in [
                ("p-1", "Proj", tmp.to_string_lossy().to_string()),
                ("p-home", "Home", format!("{chat}/")),
            ] {
                db.upsert_project(
                    id, "project", title, &root, None, "[]", false, None, &now, &now,
                )
                .unwrap();
            }
            for (id, title, model) in [
                ("t-1", "Caller", r#"{"provider":"codex","model":"gpt-5.4"}"#),
                (
                    "t-2",
                    "Review docs",
                    r#"{"provider":"claudeAgent","model":"opus"}"#,
                ),
                (
                    "t-3",
                    "Old review",
                    r#"{"provider":"claudeAgent","model":"opus"}"#,
                ),
            ] {
                db.upsert_thread(
                    id,
                    "p-1",
                    title,
                    model,
                    "approval-required",
                    "default",
                    None,
                    None,
                    "local",
                    &now,
                    &now,
                )
                .unwrap();
            }
            db.upsert_projection_turn(
                "t-1",
                "turn-1",
                None,
                None,
                "running",
                &now,
                Some(&now),
                None,
                None,
                None,
                None,
                "[]",
            )
            .unwrap();
            db.update_thread_latest_turn("t-1", Some("turn-1"), &now)
                .unwrap();
            db.set_thread_archived("t-3", true).unwrap();
        }
        let caller = GatewayCaller {
            thread_id: "t-1".into(),
            turn_id: Some("turn-1".into()),
            workspace_write: false,
            background_turn: None,
        };
        let call = |name: &'static str, args: Value| {
            let state = state.clone();
            let caller = caller.clone();
            async move {
                body(
                    &agent_gateway::call(&state, Some(&caller), name, args)
                        .await
                        .unwrap(),
                )
            }
        };

        let context = call("saint_context", json!({})).await;
        assert_eq!(context["harness"]["name"], "Saint");
        assert_eq!(context["caller"]["turnId"], "turn-1");
        assert_eq!(context["caller"]["provider"], "codex");
        assert_eq!(context["capabilities"]["threadCreate"], true);
        assert_eq!(context["capabilities"]["automations"], true);

        let projects = call("saint_list_projects", json!({})).await;
        let ids: Vec<&str> = projects["projects"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["projectId"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&"p-1"));
        assert!(
            !ids.contains(&"p-home"),
            "the legacy Home chat container is not a project"
        );
        assert_eq!(ids[0], "p-1", "the caller's own project comes first");
        let found = call("saint_list_projects", json!({ "search": "no such project" })).await;
        assert_eq!(found, json!({ "projects": [] }));

        let reviews = call("saint_list_threads", json!({ "titleContains": "REVIEW" })).await;
        assert_eq!(reviews["totalMatching"], 1);
        assert_eq!(reviews["threads"][0]["threadId"], "t-2");
        assert_eq!(reviews["threads"][0]["isSelf"], false);
        assert_eq!(reviews["threads"][0]["status"], "idle");
        let archived = call(
            "saint_list_threads",
            json!({ "provider": "claudeAgent", "includeArchived": true }),
        )
        .await;
        assert_eq!(archived["totalMatching"], 2);
        let working = call("saint_list_threads", json!({ "status": "working" })).await;
        assert_eq!(working["threads"][0]["isSelf"], true);
        let limited = call("saint_list_threads", json!({ "limit": 0 })).await;
        assert_eq!(limited["threads"].as_array().unwrap().len(), 1);
        let bad = agent_gateway::call(
            &state,
            Some(&caller),
            "saint_list_threads",
            json!({ "updatedAfter": "yesterday" }),
        )
        .await
        .unwrap();
        assert_eq!(
            bad["content"][0]["text"],
            "Argument \"updatedAfter\" must be a valid ISO timestamp."
        );
        let read = call("saint_read_thread", json!({ "threadId": "t-2" })).await;
        assert_eq!(read["title"], "Review docs");
        assert_eq!(read["goal"], Value::Null);
        assert_eq!(read["totalMessages"], 0);
        let missing = agent_gateway::call(
            &state,
            Some(&caller),
            "saint_read_thread",
            json!({ "threadId": "nope" }),
        )
        .await
        .unwrap();
        assert_eq!(
            missing["content"][0]["text"],
            "Thread \"nope\" was not found."
        );
        // Waiting: a settled turn reports its last assistant message; a running one times out.
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            db.upsert_projection_turn(
                "t-2",
                "turn-2",
                None,
                None,
                "completed",
                &now,
                Some(&now),
                Some(&now),
                None,
                None,
                None,
                "[]",
            )
            .unwrap();
            db.update_thread_latest_turn("t-2", Some("turn-2"), &now)
                .unwrap();
            db.insert_thread_message(
                "t-2",
                "a-1",
                Some("turn-2"),
                "assistant",
                "Done: 3 fixes",
                false,
                &now,
            )
            .unwrap();
        }
        let settled = call("saint_wait_for_threads", json!({ "threadIds": ["t-2"] })).await;
        assert_eq!(settled["allTerminal"], true);
        assert_eq!(settled["runIds"], json!(["turn-2"]));
        assert_eq!(settled["threads"][0]["state"], "completed");
        assert_eq!(settled["threads"][0]["summary"], "Done: 3 fixes");
        assert_eq!(
            settled["threads"][0]["readThread"]["tool"],
            "saint_read_thread"
        );
        let started = std::time::Instant::now();
        let pending = call(
            "saint_wait_for_threads",
            json!({ "threadIds": ["t-1", "t-2"], "timeoutMs": 0 }),
        )
        .await;
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(pending["timedOut"], true);
        assert_eq!(pending["allTerminal"], false);
        assert_eq!(pending["threads"][0]["state"], "running");
        assert_eq!(pending["threads"][0]["timedOut"], true);
        assert_eq!(pending["threads"][1]["timedOut"], false);
        let raw = |args: Value| {
            let state = state.clone();
            let caller = caller.clone();
            async move {
                agent_gateway::call(&state, Some(&caller), "saint_wait_for_threads", args)
                    .await
                    .unwrap()
            }
        };
        let unknown = raw(json!({ "threadIds": ["nope"] })).await;
        let error: Value =
            serde_json::from_str(unknown["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(error["error"]["code"], "thread_not_found");
        let mismatch = raw(json!({ "threadIds": ["t-1"], "runIds": [null, null] })).await;
        assert_eq!(
            mismatch["content"][0]["text"],
            "Argument \"runIds\" must have the same length as \"threadIds\"."
        );
        let invalid = raw(json!({ "threadIds": ["t-1"], "timeoutMs": 60_001 })).await;
        assert!(invalid["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("Invalid Saint wait request: "));
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn wait_summaries_keep_2000_units_marker_included() {
        let (summary, truncated) = summarize_wait_text(Some(&"x".repeat(2_500)));
        let summary = summary.as_str().unwrap();
        assert!(truncated);
        assert_eq!(summary.encode_utf16().count(), 2_000);
        assert!(summary.ends_with("\n[... truncated 526 chars]"));
        assert_eq!(summarize_wait_text(None), (Value::Null, false));
    }

    fn message(id: &str, text: &str) -> Value {
        json!({ "id": id, "role": "user", "text": text, "createdAt": "c", "updatedAt": "u" })
    }

    #[test]
    fn read_thread_pages_newest_first_and_reads_one_message_losslessly() {
        let long = format!("{}😀tail", "a".repeat(49));
        let messages = vec![
            message("m0", "first"),
            message("m1", "second"),
            message("m2", &long),
        ];
        let page = paginate_messages(
            &messages,
            &json!({ "messageLimit": 2, "maxMessageChars": 10 }),
        )
        .unwrap();
        assert_eq!(page["nextCursor"], "1");
        assert_eq!(page["effectiveMaxMessageChars"], 50);
        assert_eq!(page["messages"][0]["index"], 1);
        assert_eq!(page["messages"][1]["truncated"], true);
        // 49 'a' + the high half of the emoji is the 50-unit cut, as JavaScript slices it.
        assert!(page["messages"][1]["text"]
            .as_str()
            .unwrap()
            .ends_with("\n[... truncated 5 chars]"));
        assert_eq!(page["messages"][1]["messageVersion"], "u:55");
        let older = paginate_messages(&messages, &json!({ "cursor": "1abc" })).unwrap();
        assert_eq!(older["messages"].as_array().unwrap().len(), 1);
        assert!(older.get("nextCursor").is_none());

        // A 50-unit slice ending inside the emoji stops before it, and the next slice starts there.
        let first = paginate_messages(
            &messages,
            &json!({ "messageIndex": 2, "messageId": "m2", "messageVersion": "u:55", "maxMessageChars": 50 }),
        )
        .unwrap();
        assert_eq!(first["messagePage"]["endOffsetChars"], 49);
        assert_eq!(first["messagePage"]["nextOffsetChars"], 49);
        assert_eq!(first["messages"][0]["truncated"], true);
        let rest = paginate_messages(
            &messages,
            &json!({ "messageIndex": 2, "messageId": "m2", "messageVersion": "u:55", "messageOffsetChars": 49 }),
        )
        .unwrap();
        assert_eq!(rest["messages"][0]["text"], "😀tail");
        assert!(rest["messagePage"].get("nextOffsetChars").is_none());

        let error = |args: Value| match paginate_messages(&messages, &args) {
            Err(ToolFailure::Text(text)) => text,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            error(json!({ "messageId": "m0" })),
            "\"messageId\" requires \"messageIndex\"."
        );
        assert_eq!(
            error(json!({ "messageIndex": 0, "messageId": "m0", "messageVersion": "u:5", "messageOffsetChars": 50 })),
            "Message offset 50 is no longer valid for message 0 (current length 5). Re-read the message from offset 0."
        );
        assert_eq!(
            error(json!({ "messageIndex": 2, "messageId": "m2", "messageVersion": "u:55", "messageOffsetChars": 50 })),
            "Message offset 50 splits a Unicode character in message 2. Re-read from the previous reported boundary."
        );
        assert_eq!(
            error(json!({ "messageIndex": 1, "messageId": "m0", "messageVersion": "u:6" })),
            "Message index 1 now identifies message \"m1\"; expected \"m0\". Re-read the thread before continuing."
        );
        assert_eq!(
            error(json!({ "messageIndex": 3, "messageId": "m3", "messageVersion": "v" })),
            "Message index 3 is no longer available (thread currently has 3 messages). Re-read the thread before continuing."
        );
    }

    #[test]
    fn thread_status_prefers_pending_gates_like_typescript() {
        let status = |v: Value| derive_agent_thread_status(&v);
        assert_eq!(
            status(json!({"hasPendingApprovals": true, "latestTurn": {"state": "running"}})),
            "waiting-for-approval"
        );
        assert_eq!(
            status(json!({"hasPendingUserInput": true})),
            "waiting-for-user-input"
        );
        assert_eq!(
            status(json!({"session": {"status": "starting"}})),
            "working"
        );
        assert_eq!(status(json!({"latestTurn": {"state": "error"}})), "error");
        assert_eq!(
            status(json!({"latestTurn": {"state": "interrupted"}})),
            "interrupted"
        );
        assert_eq!(
            status(json!({"latestTurn": {"state": "completed"}})),
            "idle"
        );
    }

    #[test]
    fn a_client_scoped_server_reads_a_thread_without_locking_itself() {
        let (state, tmp) = test_state();
        let now = crate::rpc::features::now_iso();
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            let root = tmp.to_string_lossy();
            db.upsert_project(
                "p-1", "project", "Proj", &root, None, "[]", false, None, &now, &now,
            )
            .unwrap();
            db.upsert_thread(
                "t-1",
                "p-1",
                "Mine",
                r#"{"provider":"codex","model":"gpt-5.4"}"#,
                "approval-required",
                "default",
                None,
                None,
                "local",
                &now,
                &now,
            )
            .unwrap();
            db.connection()
                .execute(
                    "UPDATE projection_projects SET owner_client_id = 'desk-a'",
                    [],
                )
                .unwrap();
        }
        // On its own thread: a second lock would wait forever, and take the test run with it.
        let read = |desk: &'static str| {
            let state = state.clone();
            let (done, result) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let read = || read_thread(&state, &json!({ "threadId": "t-1" }));
                let title = agent_gateway::CALLER_SCOPE
                    .sync_scope(Some(desk.to_string()), read)
                    .map(|thread| thread["title"].clone());
                let _ = done.send(title.ok());
            });
            result
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("reading a thread must not lock the database twice")
        };
        assert_eq!(read("desk-a"), Some(json!("Mine")));
        assert_eq!(read("desk-b"), None);
    }
}
