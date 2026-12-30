//! Kanban tools (TypeScript `agentGateway/kanbanTools.ts`), with the column and attention
//! derivation of `@saint/shared/kanban` that the board UI uses, so a card's column here
//! matches what the board renders.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{json, Value};

use super::automation_tools::{assert_caller_may_drive_thread, require_thread_shell};
use super::thread_read_tools::{is_ordinary_project, summarize_thread_shell};
use super::tool_input::read_string;
use super::{load_tools, GatewayCaller, GatewayError, GatewayTool, ToolFailure, ToolGroup};
use crate::AppState;

type ToolResult = Result<Value, ToolFailure>;

/// TypeScript `MAX_CARDS_PER_BOARD`.
const MAX_CARDS_PER_BOARD: usize = 500;
/// TypeScript `MAX_KANBAN_TITLE_CHARS`.
const MAX_TITLE_CHARS: usize = 256;
/// TypeScript `MAX_KANBAN_TEXT_CHARS` (`THREAD_GOAL_MAX_CHARS`).
const MAX_TEXT_CHARS: usize = 500_000;
/// TypeScript `MAX_KANBAN_NOTES_CHARS` (`THREAD_NOTES_MAX_CHARS`).
const MAX_NOTES_CHARS: usize = 16_384;
/// TypeScript `MAX_CONCURRENT_KANBAN_WRITES_PER_CALLER`.
const MAX_CONCURRENT_WRITES_PER_CALLER: usize = 4;
/// TypeScript `KANBAN_STUCK_WARN_MS` and `KANBAN_STUCK_HARD_MS`.
const STUCK_WARN_MS: i64 = 20 * 60_000;
const STUCK_HARD_MS: i64 = 40 * 60_000;

pub(super) fn tools() -> Vec<GatewayTool> {
    load_tools(include_str!("kanban_tools.json"), ToolGroup::Kanban)
}

// ---------------------------------------------------------------------------------------------
// Column and attention derivation (`@saint/shared/kanban`)
// ---------------------------------------------------------------------------------------------

fn parse_ms(value: &Value) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|at| at.timestamp_millis())
}

fn object(value: &Value) -> Option<&Value> {
    value.is_object().then_some(value)
}

/// `canSessionAnswerPendingRequests`: a stopped or errored session can answer nothing.
fn can_answer_pending(thread: &Value) -> bool {
    object(&thread["session"]).map_or(true, |s| {
        !matches!(s["status"].as_str(), Some("stopped" | "error"))
    })
}

/// `isKanbanTurnSettled`.
fn is_turn_settled(thread: &Value) -> bool {
    let Some(turn) = object(&thread["latestTurn"]) else {
        return false;
    };
    let present = |v: &Value| v.as_str().is_some_and(|s| !s.is_empty());
    if !present(&turn["startedAt"]) || !present(&turn["completedAt"]) {
        return false;
    }
    if matches!(turn["state"].as_str(), Some("interrupted" | "error")) {
        return true;
    }
    object(&thread["session"]).map_or(true, |s| s["status"] != "running")
}

/// `hasKanbanLiveWork`.
fn has_live_work(thread: &Value) -> bool {
    if (thread["hasPendingApprovals"] == true || thread["hasPendingUserInput"] == true)
        && can_answer_pending(thread)
    {
        return true;
    }
    let turn = &thread["latestTurn"];
    if turn["state"] == "running" {
        return true;
    }
    if turn["startedAt"].as_str().is_some_and(|s| !s.is_empty()) && !is_turn_settled(thread) {
        return true;
    }
    matches!(
        thread["session"]["status"].as_str(),
        Some("starting" | "running")
    )
}

/// `kanbanHeartbeatTimestampMs`: the newest of the session and thread activity stamps. The
/// server adapter feeds the thread's `updatedAt` as both thread stamps.
fn heartbeat_age_ms(thread: &Value, now: i64) -> Option<i64> {
    let session = object(&thread["session"]).and_then(|s| parse_ms(&s["updatedAt"]));
    let heartbeat = [session, parse_ms(&thread["updatedAt"])]
        .into_iter()
        .flatten()
        .max()?;
    Some((now - heartbeat).max(0))
}

/// `deriveKanbanAwaitingYouReason`: failed, then pending approval or input, then stuck.
fn awaiting_reason(thread: &Value, now: i64) -> Option<&'static str> {
    if thread["latestTurn"]["state"] == "error" {
        return Some("failed");
    }
    let session = &thread["session"];
    if session["status"] == "error" || session["lastError"].as_str().is_some() {
        return Some("failed");
    }
    if can_answer_pending(thread) {
        if thread["hasPendingApprovals"] == true {
            return Some("pending-approval");
        }
        if thread["hasPendingUserInput"] == true {
            return Some("pending-input");
        }
    }
    if has_live_work(thread) && heartbeat_age_ms(thread, now).is_some_and(|a| a >= STUCK_HARD_MS) {
        return Some("stuck");
    }
    None
}

/// `deriveKanbanColumnV2`. The read tool does not consult Host Economy, so a hibernated
/// thread stays in its usual column, as in TypeScript.
fn derive_column(thread: &Value, now: i64) -> &'static str {
    if awaiting_reason(thread, now).is_some() {
        "awaitingYou"
    } else if has_live_work(thread) {
        "inProgress"
    } else if object(&thread["latestTurn"]).is_none() {
        "draft"
    } else {
        "done"
    }
}

/// `deriveKanbanAttention`.
fn derive_attention(thread: &Value, now: i64, needs_review: bool) -> Vec<&'static str> {
    let mut flags = Vec::new();
    let reason = awaiting_reason(thread, now);
    match reason {
        Some("pending-approval") => flags.push("awaiting-approval"),
        Some("pending-input") => flags.push("awaiting-input"),
        Some("failed") => flags.push("failed"),
        Some("stuck") => flags.push("stuck"),
        _ => {}
    }
    if has_live_work(thread)
        && heartbeat_age_ms(thread, now).is_some_and(|a| a >= STUCK_WARN_MS)
        && reason != Some("stuck")
    {
        flags.push("stuck");
    }
    if needs_review {
        flags.push("needs-review");
    }
    flags
}

/// `KANBAN_COLUMN_V2_LABELS`.
fn column_label(key: &str) -> &'static str {
    match key {
        "draft" => "Draft",
        "inProgress" => "In Progress",
        "awaitingYou" => "Awaiting you",
        "hibernated" => "Idle · hibernated",
        _ => "Done",
    }
}

/// TypeScript `deriveCard`.
fn derive_card(thread: &Value, now: i64, caller_thread_id: &str) -> Value {
    let pr = if thread["lastKnownPr"].is_object() {
        thread["lastKnownPr"].clone()
    } else {
        Value::Null
    };
    let needs_review = pr["state"] == "open";
    json!({
        "threadId": thread["id"],
        "title": thread["title"],
        "provider": thread["modelSelection"]["provider"],
        "model": thread["modelSelection"]["model"],
        "branch": thread["branch"],
        "worktreePath": thread["worktreePath"],
        "lastKnownPr": pr,
        "summary": summarize_thread_shell(thread, caller_thread_id),
        "attention": derive_attention(thread, now, needs_review),
        "column": derive_column(thread, now),
    })
}

/// TypeScript `threadHasInFlightTurn`.
fn has_in_flight_turn(thread: &Value) -> bool {
    let session = &thread["session"];
    let status = session["status"].as_str();
    (status != Some("error") && session["activeTurnId"].is_string())
        || matches!(status, Some("starting" | "running"))
        || thread["latestTurn"]["state"] == "running"
}

// ---------------------------------------------------------------------------------------------
// Write guards
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct InFlight {
    counts: HashMap<String, usize>,
    thread_keys: HashSet<String>,
    request_keys: HashMap<String, HashSet<String>>,
}

fn in_flight() -> &'static Mutex<InFlight> {
    static IN_FLIGHT: OnceLock<Mutex<InFlight>> = OnceLock::new();
    IN_FLIGHT.get_or_init(Mutex::default)
}

/// A held write slot, released when dropped (TypeScript `withKanbanWriteConcurrencyGuard`).
struct WriteSlot {
    session: String,
    key: Option<String>,
}

impl Drop for WriteSlot {
    fn drop(&mut self) {
        let Ok(mut guard) = in_flight().lock() else {
            return;
        };
        let next = guard.counts.get(&self.session).copied().unwrap_or(1) - 1;
        if next == 0 {
            guard.counts.remove(&self.session);
        } else {
            guard.counts.insert(self.session.clone(), next);
        }
        if let Some(key) = &self.key {
            if key.starts_with("thread:") {
                guard.thread_keys.remove(key);
            } else if let Some(owned) = guard.request_keys.get_mut(&self.session) {
                owned.remove(key);
                if owned.is_empty() {
                    guard.request_keys.remove(&self.session);
                }
            }
        }
    }
}

/// The in-flight key of a write: the card's thread (shared by every caller) or the caller's
/// request id.
fn in_flight_key(args: &Value, field: &str) -> Option<String> {
    let value = args[field]
        .as_str()
        .map(str::trim)
        .filter(|v| !v.is_empty())?;
    Some(format!(
        "{}:{value}",
        if field == "threadId" {
            "thread"
        } else {
            "request"
        }
    ))
}

/// Takes a write slot, or explains why the write must wait. TypeScript keys the count by
/// the caller's MCP session; Rust keys it by the caller's thread.
fn acquire_write(caller: &GatewayCaller, key: Option<String>) -> Result<WriteSlot, ToolFailure> {
    let session = caller.thread_id.clone();
    let mut guard = in_flight()
        .lock()
        .map_err(|_| ToolFailure::from("Kanban write guard is unavailable."))?;
    if let Some(key) = &key {
        let thread_scoped = key.starts_with("thread:");
        let busy = if thread_scoped {
            guard.thread_keys.contains(key)
        } else {
            guard
                .request_keys
                .get(&session)
                .is_some_and(|owned| owned.contains(key))
        };
        if busy {
            return Err(if thread_scoped {
                format!("Kanban write for \"{key}\" is already in flight; wait for it to settle instead of dispatching twice.")
            } else {
                format!("Kanban write for \"{key}\" is already in flight from this session; wait for it to settle instead of dispatching twice.")
            }
            .into());
        }
    }
    let active = guard.counts.get(&session).copied().unwrap_or(0);
    if active >= MAX_CONCURRENT_WRITES_PER_CALLER {
        return Err(format!("Too many concurrent kanban write calls ({active}) from this session; wait for in-flight create/move calls to settle.").into());
    }
    guard.counts.insert(session.clone(), active + 1);
    if let Some(key) = &key {
        if key.starts_with("thread:") {
            guard.thread_keys.insert(key.clone());
        } else {
            guard
                .request_keys
                .entry(session.clone())
                .or_default()
                .insert(key.clone());
        }
    }
    Ok(WriteSlot { session, key })
}

/// TypeScript `requireKanbanWriteAuthority`.
fn require_write_authority(state: &AppState, caller: &GatewayCaller) -> Result<(), ToolFailure> {
    if !super::caller_capabilities(state, caller).contains(&"thread:write") {
        return Err("This provider session is not authorized for thread:write.".into());
    }
    super::assert_caller_turn_active(state, caller).map_err(ToolFailure::Gateway)
}

/// TypeScript `checkTextLength`, counted in UTF-16 units like JavaScript.
fn check_length(name: &str, value: &str, max: usize) -> Result<(), ToolFailure> {
    if value.encode_utf16().count() > max {
        return Err(format!("Argument \"{name}\" must be at most {max} characters.").into());
    }
    Ok(())
}

/// TypeScript `requireOrdinaryKanbanProject`: managed chat, Studio and legacy home chat
/// containers have no board.
fn require_ordinary_project(
    state: &AppState,
    project_id: &str,
    denied: String,
) -> Result<(), ToolFailure> {
    match super::visible_project(state, project_id)? {
        Some(project) if is_ordinary_project(state, &project) => Ok(()),
        _ => Err(denied.into()),
    }
}

/// TypeScript `requireDrivableKanbanCard`: same project, drivable, on a board, not archived.
fn require_drivable_card(
    state: &AppState,
    caller: &Value,
    thread_id: &str,
) -> Result<Value, ToolFailure> {
    let card = require_thread_shell(state, thread_id)?;
    let project_id = card["projectId"].as_str().unwrap_or_default();
    if card["projectId"] != caller["projectId"] {
        return Err(format!(
            "Thread \"{thread_id}\" is in a different project. Only your own project \"{}\" can be driven.",
            caller["projectId"].as_str().unwrap_or_default()
        )
        .into());
    }
    assert_caller_may_drive_thread(state, caller, &card)
        .map_err(|failure| ToolFailure::Text(failure_text(&failure)))?;
    require_ordinary_project(
        state,
        project_id,
        format!("Thread \"{thread_id}\" is in a container project with no Kanban board."),
    )?;
    if !card["archivedAt"].is_null() {
        return Err(format!("Thread \"{thread_id}\" is archived and has no board card.").into());
    }
    Ok(card)
}

/// TypeScript `errorText`: the message of any failure.
fn failure_text(failure: &ToolFailure) -> String {
    match failure {
        ToolFailure::Text(text) => text.clone(),
        ToolFailure::Gateway(error) => error.message.clone(),
    }
}

/// TypeScript `buildModelSelection`: an explicit model wins, then the caller's own model
/// on the same provider, then the provider's default.
fn build_model_selection(
    provider: &str,
    model: Option<&str>,
    fallback: &Value,
) -> Result<Value, ToolFailure> {
    let inherited = (fallback["provider"] == provider).then_some(fallback);
    let effective = model
        .map(str::to_string)
        .or_else(|| inherited.and_then(|s| s["model"].as_str().map(str::to_string)))
        .or_else(|| crate::rpc::features::flow_fallback_model(provider).map(str::to_string))
        .ok_or_else(|| {
            ToolFailure::from(format!(
                "Provider \"{provider}\" has no default model; pass an explicit \"model\" argument."
            ))
        })?;
    let mut selection = inherited.cloned().unwrap_or_else(|| json!({}));
    selection["provider"] = json!(provider);
    selection["model"] = json!(effective);
    if model.is_some() && model != inherited.and_then(|s| s["model"].as_str()) {
        if let Some(map) = selection.as_object_mut() {
            map.remove("options");
        }
    }
    Ok(selection)
}

/// The provider the caller's session runs on (TypeScript `ToolContext.callerProvider`).
fn caller_provider(shell: &Value) -> String {
    shell["modelSelection"]["provider"]
        .as_str()
        .or_else(|| shell["session"]["providerName"].as_str())
        .filter(|p| !p.is_empty())
        .unwrap_or("codex")
        .to_string()
}

async fn dispatch(state: &Arc<AppState>, command: Value) -> Result<Value, ToolFailure> {
    crate::rpc::orchestration::dispatch_command(state.clone(), command)
        .await
        .map_err(|e| ToolFailure::Text(e.message))
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn iso(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

// ---------------------------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------------------------

pub(super) async fn call(
    state: &Arc<AppState>,
    caller: &GatewayCaller,
    name: &str,
    args: &Value,
) -> ToolResult {
    let result = match name {
        "saint_read_kanban_board" => read_board(state, caller, args),
        "saint_read_kanban_card" => read_card(state, caller, args),
        "saint_create_kanban_task" => {
            let _slot = acquire_write(caller, in_flight_key(args, "requestId"))?;
            create_task(state, caller, args).await
        }
        "saint_move_kanban_card" => {
            let _slot = acquire_write(caller, in_flight_key(args, "threadId"))?;
            move_card(state, caller, args).await
        }
        "saint_create_kanban_draft" => {
            let _slot = acquire_write(caller, in_flight_key(args, "requestId"))?;
            create_draft(state, caller, args).await
        }
        "saint_delete_kanban_card" => {
            let _slot = acquire_write(caller, in_flight_key(args, "threadId"))?;
            delete_card(state, caller, args).await
        }
        "saint_update_kanban_card" => {
            let _slot = acquire_write(caller, in_flight_key(args, "threadId"))?;
            update_card(state, caller, args).await
        }
        "saint_set_kanban_goal" => {
            let _slot = acquire_write(caller, in_flight_key(args, "threadId"))?;
            set_goal(state, caller, args).await
        }
        other => return Err(format!("Unknown Saint tool \"{other}\".").into()),
    };
    // TypeScript `withKanbanToolAudit`: who moved what where, without prompt bodies.
    let outcome = match &result {
        Err(_) => "error",
        Ok(value) if value["truncated"] == true => "truncated",
        Ok(_) => "ok",
    };
    let audit = |key: &str| args[key].as_str().map(str::trim).filter(|v| !v.is_empty());
    tracing::info!(
        tool = name,
        caller_thread_id = %caller.thread_id,
        outcome,
        thread_id = audit("threadId"),
        target = audit("target"),
        project_id = audit("projectId"),
        request_id = audit("requestId"),
        "agent_gateway.kanban_tool"
    );
    result
}

/// TypeScript `saint_read_kanban_board`.
fn read_board(state: &AppState, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let caller_shell = require_thread_shell(state, &caller.thread_id)?;
    let caller_project = caller_shell["projectId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let requested = read_string(args, "projectId", false)?;
    if let Some(requested) = requested.as_deref().filter(|r| *r != caller_project) {
        return Err(format!(
            "Cannot read board for project \"{requested}\"; use the caller's project \"{caller_project}\"."
        )
        .into());
    }
    let project_id = requested.unwrap_or(caller_project);
    let snapshot = super::thread_read_tools::snapshot(state)?;
    let at = now_ms();
    let threads = snapshot["threads"].as_array().cloned().unwrap_or_default();
    let mut emitted = 0;
    let mut truncated = false;
    let mut projects = Vec::new();
    let visible = snapshot["projects"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| project_id.is_empty() || p["id"] == project_id.as_str())
        .filter(|p| is_ordinary_project(state, p));
    for project in visible {
        if truncated {
            break;
        }
        let before = emitted;
        let mut buckets: HashMap<&'static str, Vec<Value>> = HashMap::new();
        for thread in &threads {
            if thread["projectId"] != project["id"] || !thread["archivedAt"].is_null() {
                continue;
            }
            if emitted >= MAX_CARDS_PER_BOARD {
                truncated = true;
                break;
            }
            let card = derive_card(thread, at, &caller.thread_id);
            let column = derive_column(thread, at);
            buckets.entry(column).or_default().push(card);
            emitted += 1;
        }
        // Truncation inside this project before it emitted anything drops the empty row.
        if truncated && emitted == before {
            break;
        }
        let columns: Vec<Value> = ["draft", "inProgress", "awaitingYou", "done"]
            .iter()
            .map(|key| {
                let mut cards = buckets.remove(key).unwrap_or_default();
                cards.sort_by(|a, b| {
                    let updated =
                        |c: &Value| c["summary"]["updatedAt"].as_str().map(str::to_string);
                    updated(b).cmp(&updated(a))
                });
                json!({ "key": key, "label": column_label(key), "cards": cards })
            })
            .collect();
        projects.push(json!({
            "projectId": project["id"],
            "name": project["title"],
            "columns": columns,
        }));
    }
    let mut result = json!({
        "projects": projects,
        "asOf": iso(at),
        "callerThreadId": caller.thread_id,
        "truncated": truncated,
    });
    if truncated {
        result["truncatedReason"] = json!(format!(
            "Board read capped at {MAX_CARDS_PER_BOARD} cards; use saint_read_kanban_card for a single thread."
        ));
    }
    Ok(result)
}

/// TypeScript `saint_read_kanban_card`.
fn read_card(state: &AppState, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let thread_id = read_string(args, "threadId", true)?.unwrap_or_default();
    let caller_shell = require_thread_shell(state, &caller.thread_id)?;
    let thread = require_thread_shell(state, &thread_id)?;
    if thread["projectId"] != caller_shell["projectId"] {
        return Err(format!(
            "Thread \"{thread_id}\" is in a different project. Use saint_read_kanban_board for your own project \"{}\".",
            caller_shell["projectId"].as_str().unwrap_or_default()
        )
        .into());
    }
    require_ordinary_project(
        state,
        thread["projectId"].as_str().unwrap_or_default(),
        format!("Thread \"{thread_id}\" is not in an ordinary project and has no Kanban card."),
    )?;
    if !thread["archivedAt"].is_null() {
        return Err(format!("Thread \"{thread_id}\" is archived and has no board card.").into());
    }
    Ok(json!({
        "card": derive_card(&thread, now_ms(), &caller.thread_id),
        "asOf": iso(now_ms()),
        "callerThreadId": caller.thread_id,
    }))
}

/// A short card view of a created thread; a projection that has not caught up yet must
/// not turn a successful creation into an error.
fn created_card(
    state: &AppState,
    caller: &GatewayCaller,
    thread_id: &str,
    title: &str,
    column: &str,
) -> Value {
    match require_thread_shell(state, thread_id) {
        Ok(thread) => {
            let at = now_ms();
            let view = derive_card(&thread, at, &caller.thread_id);
            json!({
                "threadId": thread["id"],
                "title": thread["title"],
                "column": view["column"],
                "attention": view["attention"],
            })
        }
        Err(_) => {
            json!({ "threadId": thread_id, "title": title, "column": column, "attention": [] })
        }
    }
}

/// TypeScript `saint_create_kanban_task`: runs the creation saga for one thread.
async fn create_task(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    require_write_authority(state, caller)?;
    let title = read_string(args, "title", true)?.unwrap_or_default();
    let description = read_string(args, "description", false)?;
    check_length("title", &title, MAX_TITLE_CHARS)?;
    if let Some(description) = &description {
        check_length("description", description, MAX_TEXT_CHARS)?;
    }
    let project_id = read_string(args, "projectId", false)?;
    let model = read_string(args, "model", false)?;
    let request_id = read_string(args, "requestId", true)?.unwrap_or_default();
    let caller_shell = require_thread_shell(state, &caller.thread_id)?;
    let caller_project = caller_shell["projectId"].as_str().unwrap_or_default();
    if let Some(project_id) = project_id.as_deref().filter(|p| *p != caller_project) {
        return Err(format!(
            "Cannot create a task in project \"{project_id}\"; use the caller's own project \"{caller_project}\"."
        )
        .into());
    }
    require_ordinary_project(
        state,
        caller_project,
        format!("Cannot create a Kanban task from project \"{caller_project}\" — container projects have no board."),
    )?;
    let target = build_model_selection(
        &caller_provider(&caller_shell),
        model.as_deref(),
        &caller_shell["modelSelection"],
    )?;
    let input = json!({
        "requestId": request_id,
        "threads": [{
            "title": title,
            "prompt": description.as_deref().unwrap_or(&title),
            "target": target,
            "projectId": caller_project,
        }],
    });
    // TypeScript runs the creation saga directly here, without the Hub work queue.
    let input = super::creation_input::decode_create_threads_input(&input)?;
    let batch = super::create_threads::run_detached(
        state,
        super::create_threads::CreationContext::Session(caller.clone()),
        input,
    )
    .await?;
    let created = batch["threads"][0]["threadId"]
        .as_str()
        .or_else(|| batch["threadIds"][0].as_str())
        .map(str::to_string);
    let Some(created) = created else {
        return Ok(batch);
    };
    let card = created_card(state, caller, &created, &title, "inProgress");
    Ok(json!({
        "operationId": batch["operationId"],
        "threadId": created,
        "title": card["title"],
        "status": "task_dispatched",
        "card": card,
    }))
}

/// TypeScript `saint_move_kanban_card`.
async fn move_card(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    require_write_authority(state, caller)?;
    let thread_id = read_string(args, "threadId", true)?.unwrap_or_default();
    let target = read_string(args, "target", true)?.unwrap_or_default();
    if target != "inProgress" && target != "done" {
        return Err("Argument \"target\" must be \"inProgress\" or \"done\".".into());
    }
    let message = read_string(args, "message", false)?;
    if let Some(message) = &message {
        check_length("message", message, MAX_TEXT_CHARS)?;
    }
    let caller_shell = require_thread_shell(state, &caller.thread_id)?;
    let card = require_drivable_card(state, &caller_shell, &thread_id)?;
    let at = now_ms();
    let view = derive_card(&card, at, &caller.thread_id);
    let column = view["column"].as_str().unwrap_or_default().to_string();
    let payload = |column: &str| json!({ "threadId": thread_id, "column": column, "attention": view["attention"] });
    let failed = view["attention"]
        .as_array()
        .is_some_and(|flags| flags.iter().any(|f| f == "failed"));
    if target == "inProgress" {
        if column == "awaitingYou" && !failed {
            // Human attention: starting a turn here would stomp it.
            return Ok(json!({
                "threadId": thread_id,
                "target": target,
                "alreadyInProgress": true,
                "awaitingYou": true,
                "card": payload(&column),
            }));
        }
        if column == "inProgress" {
            return Ok(json!({
                "threadId": thread_id,
                "target": target,
                "alreadyInProgress": true,
                "card": payload(&column),
            }));
        }
        let text = message.or_else(|| {
            object(&card["latestTurn"])
                .is_none()
                .then(|| "Continue this task.".to_string())
        });
        let Some(text) = text else {
            return Err(
                "Argument \"message\" is required to restart a settled thread into a new turn."
                    .into(),
            );
        };
        let suffix = uuid::Uuid::new_v4();
        dispatch(
            state,
            json!({
                "type": "thread.turn.start",
                "commandId": format!("agent:{suffix}:kanban-move"),
                "threadId": thread_id,
                "message": {
                    "messageId": format!("agent:{suffix}:message"),
                    "role": "user",
                    "text": text,
                    "attachments": [],
                },
                "dispatchMode": "queue",
                "dispatchOrigin": "agent",
                "runtimeMode": card["runtimeMode"],
                "interactionMode": card["interactionMode"],
                "createdAt": crate::rpc::features::now_iso(),
            }),
        )
        .await?;
        return Ok(json!({
            "threadId": thread_id,
            "target": target,
            "turnStarted": true,
            "card": payload("inProgress"),
        }));
    }
    if column == "awaitingYou" {
        return Err("Awaiting-you cards cannot be force-moved: wait for the human response, then poll with saint_read_kanban_card.".into());
    }
    if column == "done" {
        return Ok(json!({
            "threadId": thread_id,
            "target": target,
            "alreadyDone": true,
            "card": payload(&column),
        }));
    }
    if !has_in_flight_turn(&card) {
        return Err(GatewayError::new(
            "operation_failed",
            format!("Card \"{thread_id}\" has no in-flight turn to settle; only a running card can be moved to Done."),
            Some(json!({ "threadId": thread_id, "target": target, "column": column })),
        )
        .into());
    }
    let dispatched = dispatch(
        state,
        json!({
            "type": "thread.turn.interrupt",
            "commandId": format!("agent:{}:kanban-interrupt", uuid::Uuid::new_v4()),
            "threadId": thread_id,
            "createdAt": crate::rpc::features::now_iso(),
        }),
    )
    .await?;
    Ok(json!({
        "threadId": thread_id,
        "target": target,
        "interruptRequested": true,
        "eventSequence": dispatched["sequence"],
        "card": payload(&column),
    }))
}

/// TypeScript `saint_create_kanban_draft`: a local thread with no turn yet.
async fn create_draft(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    require_write_authority(state, caller)?;
    let title = read_string(args, "title", true)?.unwrap_or_default();
    let description = read_string(args, "description", false)?;
    check_length("title", &title, MAX_TITLE_CHARS)?;
    if let Some(description) = &description {
        check_length("description", description, MAX_NOTES_CHARS)?;
    }
    let project_id = read_string(args, "projectId", false)?;
    let model = read_string(args, "model", false)?;
    read_string(args, "requestId", true)?;
    let caller_shell = require_thread_shell(state, &caller.thread_id)?;
    if caller_shell["envMode"] == "worktree" {
        return Err("Kanban drafts currently use the local checkout and cannot be created from an isolated worktree. Use saint_create_kanban_task to create an isolated task, or ask the user to create a draft from a local thread.".into());
    }
    let caller_project = caller_shell["projectId"].as_str().unwrap_or_default();
    if let Some(project_id) = project_id.as_deref().filter(|p| *p != caller_project) {
        return Err(format!(
            "Cannot create a draft in project \"{project_id}\"; use the caller's own project \"{caller_project}\"."
        )
        .into());
    }
    require_ordinary_project(
        state,
        caller_project,
        format!("Cannot create a Kanban draft from project \"{caller_project}\" — container projects have no board."),
    )?;
    let selection = build_model_selection(
        &caller_provider(&caller_shell),
        model.as_deref(),
        &caller_shell["modelSelection"],
    )?;
    let created = uuid::Uuid::new_v4().to_string();
    let runtime_mode = if caller_shell["runtimeMode"] == "full-access" {
        "full-access"
    } else {
        "approval-required"
    };
    let mut command = json!({
        "type": "thread.create",
        "commandId": format!("agent:{}:kanban-draft", uuid::Uuid::new_v4()),
        "threadId": created,
        "projectId": caller_project,
        "title": title,
        "modelSelection": selection,
        "runtimeMode": runtime_mode,
        "interactionMode": caller_shell["interactionMode"],
        "envMode": "local",
        "branch": null,
        "worktreePath": null,
        "creationSource": "saint_mcp",
        "sourceThreadId": caller.thread_id,
        "createdAt": crate::rpc::features::now_iso(),
    });
    if let Some(turn_id) = &caller.turn_id {
        command["sourceTurnId"] = json!(turn_id);
    }
    dispatch(state, command).await?;
    if let Some(description) = description {
        dispatch(
            state,
            json!({
                "type": "thread.meta.update",
                "commandId": format!("agent:{}:kanban-update", uuid::Uuid::new_v4()),
                "threadId": created,
                "notes": description,
            }),
        )
        .await
        .map_err(|failure| {
            ToolFailure::Text(format!(
                "Draft \"{created}\" was created but storing its description failed: {}",
                failure_text(&failure)
            ))
        })?;
    }
    let card = created_card(state, caller, &created, &title, "draft");
    Ok(json!({
        "threadId": created,
        "title": card["title"],
        "status": "draft_created",
        "card": card,
    }))
}

/// TypeScript `saint_delete_kanban_card`.
async fn delete_card(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    require_write_authority(state, caller)?;
    let thread_id = read_string(args, "threadId", true)?.unwrap_or_default();
    let caller_shell = require_thread_shell(state, &caller.thread_id)?;
    let card = require_drivable_card(state, &caller_shell, &thread_id)?;
    if has_in_flight_turn(&card) {
        return Err(format!("Card \"{thread_id}\" has a live turn; settle it with saint_move_kanban_card first — deleting now would strand running provider work.").into());
    }
    dispatch(
        state,
        json!({
            "type": "thread.delete",
            "commandId": format!("agent:{}:kanban-delete", uuid::Uuid::new_v4()),
            "threadId": thread_id,
        }),
    )
    .await?;
    Ok(json!({ "threadId": thread_id, "deleted": true }))
}

/// TypeScript `saint_update_kanban_card`.
async fn update_card(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    require_write_authority(state, caller)?;
    let thread_id = read_string(args, "threadId", true)?.unwrap_or_default();
    let title = read_string(args, "title", false)?;
    let description = read_string(args, "description", false)?;
    if let Some(title) = &title {
        check_length("title", title, MAX_TITLE_CHARS)?;
    }
    if let Some(description) = &description {
        check_length("description", description, MAX_NOTES_CHARS)?;
    }
    if title.is_none() && description.is_none() {
        return Err("Provide \"title\" and/or \"description\" to update.".into());
    }
    let caller_shell = require_thread_shell(state, &caller.thread_id)?;
    let card = require_drivable_card(state, &caller_shell, &thread_id)?;
    let mut command = json!({
        "type": "thread.meta.update",
        "commandId": format!("agent:{}:kanban-update", uuid::Uuid::new_v4()),
        "threadId": thread_id,
    });
    if let Some(title) = &title {
        command["title"] = json!(title);
    }
    if let Some(description) = &description {
        command["notes"] = json!(description);
    }
    dispatch(state, command).await?;
    let view = derive_card(&card, now_ms(), &caller.thread_id);
    let shown_title = title
        .clone()
        .map_or_else(|| card["title"].clone(), Value::String);
    Ok(json!({
        "threadId": thread_id,
        "title": shown_title,
        "titleUpdated": title.is_some(),
        "descriptionUpdated": description.is_some(),
        "card": { "threadId": thread_id, "title": shown_title, "column": view["column"] },
    }))
}

/// TypeScript `saint_set_kanban_goal`: null or an empty string clears the goal.
async fn set_goal(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    require_write_authority(state, caller)?;
    let thread_id = read_string(args, "threadId", true)?.unwrap_or_default();
    let goal = match args.get("goal") {
        None => return Err("Missing required argument \"goal\".".into()),
        Some(Value::Null) => String::new(),
        Some(Value::String(goal)) => goal.trim().to_string(),
        Some(_) => return Err("Argument \"goal\" must be a string or null.".into()),
    };
    if goal.encode_utf16().count() > MAX_TEXT_CHARS {
        return Err(
            format!("Argument \"goal\" must be at most {MAX_TEXT_CHARS} characters.").into(),
        );
    }
    let caller_shell = require_thread_shell(state, &caller.thread_id)?;
    require_drivable_card(state, &caller_shell, &thread_id)?;
    dispatch(
        state,
        json!({
            "type": "thread.meta.update",
            "commandId": format!("agent:{}:kanban-update", uuid::Uuid::new_v4()),
            "threadId": thread_id,
            "goal": goal,
        }),
    )
    .await?;
    Ok(json!({
        "threadId": thread_id,
        "goal": if goal.is_empty() { Value::Null } else { Value::String(goal) },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_gateway::flow_tools::tests::{body_of, call_as, running, text_of};

    fn at(text: &str) -> i64 {
        parse_ms(&json!(text)).unwrap()
    }

    #[test]
    fn columns_and_attention_follow_the_shared_derivation() {
        let now = at("2026-12-22T10:00:00.000Z");
        let fresh = "2026-12-22T09:59:00.000Z";
        let draft = json!({ "latestTurn": null, "session": null, "updatedAt": fresh });
        assert_eq!(derive_column(&draft, now), "draft");
        let done = json!({
            "latestTurn": { "state": "completed", "startedAt": fresh, "completedAt": fresh },
            "session": { "status": "ready", "updatedAt": fresh },
            "updatedAt": fresh,
        });
        assert_eq!(derive_column(&done, now), "done");
        let running = json!({
            "latestTurn": { "state": "running", "startedAt": fresh, "completedAt": null },
            "session": { "status": "running", "updatedAt": fresh, "activeTurnId": "turn-1" },
            "updatedAt": fresh,
        });
        assert_eq!(derive_column(&running, now), "inProgress");
        assert!(has_in_flight_turn(&running));
        // A pending approval waits on the human; a stopped session can answer nothing.
        let mut approval = running.clone();
        approval["hasPendingApprovals"] = json!(true);
        assert_eq!(derive_column(&approval, now), "awaitingYou");
        assert_eq!(
            derive_attention(&approval, now, true),
            ["awaiting-approval", "needs-review"]
        );
        let mut dead = done.clone();
        dead["hasPendingUserInput"] = json!(true);
        dead["session"]["status"] = json!("stopped");
        assert_eq!(derive_column(&dead, now), "done");
        // Failed wins over a pending flag.
        let mut failed = approval.clone();
        failed["session"]["lastError"] = json!("boom");
        assert_eq!(derive_attention(&failed, now, false), ["failed"]);
        // Live work 25 minutes quiet warns; 45 minutes quiet hoists it to Awaiting you.
        let mut warn = running.clone();
        warn["session"]["updatedAt"] = json!("2026-12-22T09:35:00.000Z");
        warn["updatedAt"] = json!("2026-12-22T09:35:00.000Z");
        assert_eq!(derive_column(&warn, now), "inProgress");
        assert_eq!(derive_attention(&warn, now, false), ["stuck"]);
        let mut hard = warn.clone();
        hard["session"]["updatedAt"] = json!("2026-12-22T09:15:00.000Z");
        hard["updatedAt"] = json!("2026-12-22T09:15:00.000Z");
        assert_eq!(derive_column(&hard, now), "awaitingYou");
        assert_eq!(derive_attention(&hard, now, false), ["stuck"]);
    }

    #[test]
    fn writes_on_one_card_are_serialized_across_callers() {
        let a = GatewayCaller {
            thread_id: "kanban-guard-a".into(),
            turn_id: None,
            workspace_write: false,
            background_turn: None,
        };
        let b = GatewayCaller {
            thread_id: "kanban-guard-b".into(),
            turn_id: None,
            workspace_write: false,
            background_turn: None,
        };
        let key = || in_flight_key(&json!({ "threadId": " kanban-guard-card " }), "threadId");
        let held = acquire_write(&a, key()).unwrap();
        let refused = acquire_write(&b, key()).err().unwrap();
        assert_eq!(
            refused,
            ToolFailure::Text("Kanban write for \"thread:kanban-guard-card\" is already in flight; wait for it to settle instead of dispatching twice.".into())
        );
        drop(held);
        assert!(acquire_write(&b, key()).is_ok());
        // Four writes per caller at once; request keys belong to their session.
        let slots: Vec<_> = (0..4).map(|_| acquire_write(&a, None).unwrap()).collect();
        assert!(
            matches!(acquire_write(&a, None), Err(ToolFailure::Text(t)) if t.starts_with("Too many concurrent kanban write calls (4)"))
        );
        drop(slots);
        let request = || in_flight_key(&json!({ "requestId": "r-1" }), "requestId");
        let _mine = acquire_write(&a, request()).unwrap();
        assert!(acquire_write(&b, request()).is_ok());
        assert!(acquire_write(&a, request()).is_err());
    }

    #[test]
    fn the_model_falls_back_to_the_callers_own_then_the_default() {
        let caller = json!({ "provider": "codex", "model": "gpt-5.4", "options": { "x": 1 } });
        assert_eq!(
            build_model_selection("codex", None, &caller).unwrap(),
            caller
        );
        assert_eq!(
            build_model_selection("codex", Some("gpt-6"), &caller).unwrap(),
            json!({ "provider": "codex", "model": "gpt-6" })
        );
        assert_eq!(
            build_model_selection("claudeAgent", None, &caller).unwrap()["model"],
            "claude-opus-5-5"
        );
        assert!(build_model_selection("unknown", None, &caller).is_err());
    }

    #[tokio::test]
    async fn an_agent_drafts_edits_and_deletes_a_card_on_its_own_board() {
        let (state, tmp) = crate::rpc::features::tests::test_state();
        let now = crate::rpc::features::now_iso();
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            for (id, kind) in [("p-1", "project"), ("p-2", "project"), ("p-chat", "chat")] {
                let root = tmp.join(id);
                std::fs::create_dir_all(&root).unwrap();
                db.upsert_project(
                    id,
                    kind,
                    id,
                    &root.to_string_lossy(),
                    None,
                    "[]",
                    false,
                    None,
                    &now,
                    &now,
                )
                .unwrap();
            }
            db.upsert_thread(
                "t-other",
                "p-2",
                "Other",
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
        }
        running(&state, "t-1", "t-1:turn");
        // The goal below starts a turn, which may not reach a provider installed here.
        let mut settings = crate::rpc::server_and_provider::load_settings(&state);
        settings["providers"]["codex"]["binaryPath"] = json!("/nonexistent/codex");
        crate::rpc::server_and_provider::save_settings(&state, &settings).unwrap();

        let draft = body_of(
            &call_as(
                &state,
                "t-1",
                "saint_create_kanban_draft",
                json!({ "requestId": "r-1", "title": " Write docs ", "description": "Cover the API" }),
            )
            .await,
        );
        assert_eq!(draft["status"], "draft_created");
        assert_eq!(draft["title"], "Write docs");
        assert_eq!(draft["card"]["column"], "draft");
        let card_id = draft["threadId"].as_str().unwrap().to_string();
        let shell = require_thread_shell(&state, &card_id).unwrap();
        let detail =
            super::super::automation_tools::db_read(&state, |db| db.get_thread_json(&card_id))
                .unwrap()
                .unwrap();
        assert_eq!(detail["notes"], "Cover the API");
        assert_eq!(shell["sourceThreadId"], "t-1");
        assert_eq!(
            shell["modelSelection"]["model"], "gpt-5.4",
            "inherits the caller's model"
        );

        let board = body_of(&call_as(&state, "t-1", "saint_read_kanban_board", json!({})).await);
        assert_eq!(board["truncated"], false);
        let projects = board["projects"].as_array().unwrap();
        assert_eq!(projects.len(), 1, "{board}");
        let columns = &projects[0]["columns"];
        assert_eq!(columns[0]["key"], "draft");
        assert_eq!(columns[0]["cards"][0]["threadId"], card_id.as_str());
        assert_eq!(columns[1]["label"], "In Progress");
        assert_eq!(columns[1]["cards"][0]["threadId"], "t-1");
        assert_eq!(
            text_of(
                &call_as(
                    &state,
                    "t-1",
                    "saint_read_kanban_board",
                    json!({ "projectId": "p-2" })
                )
                .await
            ),
            "Cannot read board for project \"p-2\"; use the caller's project \"p-1\"."
        );
        assert_eq!(
            text_of(&call_as(&state, "t-1", "saint_read_kanban_card", json!({ "threadId": "t-other" })).await),
            "Thread \"t-other\" is in a different project. Use saint_read_kanban_board for your own project \"p-1\"."
        );

        let updated = body_of(
            &call_as(
                &state,
                "t-1",
                "saint_update_kanban_card",
                json!({ "threadId": card_id, "title": "Docs v2" }),
            )
            .await,
        );
        assert_eq!(
            updated,
            json!({
                "threadId": card_id,
                "title": "Docs v2",
                "titleUpdated": true,
                "descriptionUpdated": false,
                "card": { "threadId": card_id, "title": "Docs v2", "column": "draft" },
            })
        );
        assert_eq!(
            text_of(
                &call_as(
                    &state,
                    "t-1",
                    "saint_update_kanban_card",
                    json!({ "threadId": card_id })
                )
                .await
            ),
            "Provide \"title\" and/or \"description\" to update."
        );
        // A draft has no turn to settle, and a live card cannot be deleted.
        let refused = call_as(
            &state,
            "t-1",
            "saint_move_kanban_card",
            json!({ "threadId": card_id, "target": "done" }),
        )
        .await;
        assert_eq!(refused["isError"], true);
        assert!(
            text_of(&refused).contains("\"operation_failed\""),
            "{refused}"
        );
        assert_eq!(
            text_of(
                &call_as(
                    &state,
                    "t-1",
                    "saint_move_kanban_card",
                    json!({ "threadId": "t-1", "target": "inProgress" })
                )
                .await
            ),
            json!({
                "threadId": "t-1",
                "target": "inProgress",
                "alreadyInProgress": true,
                "card": { "threadId": "t-1", "column": "inProgress", "attention": [] },
            })
            .to_string()
        );
        assert!(text_of(
            &call_as(
                &state,
                "t-1",
                "saint_delete_kanban_card",
                json!({ "threadId": "t-1" })
            )
            .await
        )
        .contains("has a live turn"));
        let goal = body_of(
            &call_as(
                &state,
                "t-1",
                "saint_set_kanban_goal",
                json!({ "threadId": card_id, "goal": " Ship " }),
            )
            .await,
        );
        assert_eq!(goal, json!({ "threadId": card_id, "goal": "Ship" }));
        assert_eq!(
            require_thread_shell(&state, &card_id).unwrap()["goal"],
            "Ship"
        );
        let cleared = body_of(
            &call_as(
                &state,
                "t-1",
                "saint_set_kanban_goal",
                json!({ "threadId": card_id, "goal": null }),
            )
            .await,
        );
        assert_eq!(cleared["goal"], Value::Null);
        while state.turn_runtime.is_occupied(&card_id) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let deleted = body_of(
            &call_as(
                &state,
                "t-1",
                "saint_delete_kanban_card",
                json!({ "threadId": card_id }),
            )
            .await,
        );
        assert_eq!(deleted, json!({ "threadId": card_id, "deleted": true }));

        // Container projects have no board.
        state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .upsert_thread(
                "t-chat",
                "p-chat",
                "Chat",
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
        running(&state, "t-chat", "t-chat:turn");
        assert_eq!(
            text_of(&call_as(&state, "t-chat", "saint_create_kanban_draft", json!({ "requestId": "r-2", "title": "x" })).await),
            "Cannot create a Kanban draft from project \"p-chat\" — container projects have no board."
        );
        let _ = std::fs::remove_dir_all(tmp);
    }
}
