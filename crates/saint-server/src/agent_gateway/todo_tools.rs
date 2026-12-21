//! To-do tools (TypeScript `agentGateway/todoTools.ts`): an agent adds, lists and edits the
//! user's to-dos through the same service as the Tasks view.

use std::sync::Arc;

use serde_json::{json, Map, Value};
use sha2::Digest as _;

use super::automation_tools::{db_read, require_thread_shell};
use super::thread_read_tools::is_ordinary_project;
use super::tool_input::{read_bool, read_string, required_string};
use super::{load_tools, GatewayCaller, GatewayTool, ToolFailure, ToolGroup};
use crate::todo_service::{self, TodoError};
use crate::AppState;

type ToolResult = Result<Value, ToolFailure>;

/// Past this many rows `saint_list_todos` reports `truncated: true`.
const MAX_LISTED_TODOS: usize = 200;
/// A list row carries a notes preview; selecting one to-do by id returns its notes whole.
const LISTED_NOTES_PREVIEW_CHARS: usize = 500;

pub(super) fn tools() -> Vec<GatewayTool> {
    load_tools(include_str!("todo_tools.json"), ToolGroup::Todo)
}

pub(super) async fn call(
    state: &Arc<AppState>,
    caller: &GatewayCaller,
    name: &str,
    args: &Value,
) -> ToolResult {
    match name {
        "saint_create_todo" => create_todo(state, caller, args),
        "saint_list_todos" => list_todos(state, args),
        "saint_update_todo" => update_todo(state, args),
        other => Err(format!("Unknown Saint tool \"{other}\".").into()),
    }
}

/// The tool's view of a service failure: schema refusals read as invalid tool input.
fn tool_error(error: TodoError) -> ToolFailure {
    match error {
        TodoError::Invalid(message) => format!("Invalid tool input: {message}").into(),
        TodoError::Service(message) => message.into(),
    }
}

/// The to-do id a create maps to: a retry with the same requestId lands on the same to-do.
fn todo_id_for_request(caller_thread_id: &str, request_id: &str) -> String {
    let digest = sha2::Sha256::digest(format!("{caller_thread_id}\n{request_id}"));
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("todo:{}", &hex[..32])
}

/// Copies the listed args that were sent; null counts as sent only for `nullable` keys.
fn pick_sent_args(args: &Value, keys: &[&str], nullable: &[&str]) -> Map<String, Value> {
    let mut picked = Map::new();
    for key in keys {
        match args.get(*key) {
            None => {}
            Some(Value::Null) if !nullable.contains(key) => {}
            Some(value) => {
                picked.insert((*key).to_string(), value.clone());
            }
        }
    }
    picked
}

/// TypeScript `toToolTodo`.
fn to_tool_todo(todo: &Value, preview_notes: bool) -> Value {
    let notes = todo["notes"].as_str().unwrap_or_default();
    let units: Vec<u16> = notes.encode_utf16().collect();
    let cuts = preview_notes && units.len() > LISTED_NOTES_PREVIEW_CHARS;
    let shown = if cuts {
        String::from_utf16_lossy(&units[..LISTED_NOTES_PREVIEW_CHARS])
    } else {
        notes.to_string()
    };
    let mut out = json!({ "id": todo["id"], "title": todo["title"], "notes": shown });
    if cuts {
        out["notesTruncated"] = json!(true);
    }
    for key in ["priority", "projectId", "dueDate", "threadId"] {
        out[key] = todo[key].clone();
    }
    out["completed"] = json!(!todo["completedAt"].is_null());
    for key in ["completedAt", "createdAt", "updatedAt"] {
        out[key] = todo[key].clone();
    }
    out
}

/// The project when it is one the Tasks view lists and the caller's desktop owns.
fn find_ordinary_project(
    state: &AppState,
    project_id: &str,
) -> Result<Option<String>, ToolFailure> {
    let project = db_read(state, |db| db.get_project_json(project_id))?;
    let scope = super::caller_scope();
    Ok(project
        .filter(|p| scope.is_none() || p["ownerClientId"].as_str() == scope.as_deref())
        .filter(|p| is_ordinary_project(state, p))
        .and_then(|p| p["id"].as_str().map(ToString::to_string)))
}

/// A project the caller named must be one the user can see a to-do filed under.
fn require_ordinary_project(state: &AppState, raw: &Value) -> Result<String, ToolFailure> {
    let id = raw
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            ToolFailure::from("Argument \"projectId\" must be a non-empty string or null.")
        })?;
    find_ordinary_project(state, id)?.ok_or_else(|| {
        format!(
            "Project \"{id}\" was not found. Use saint_list_projects, or pass null for a to-do with no project."
        )
        .into()
    })
}

/// Where a new to-do is filed: the named project, none for null, else the caller's own
/// project when the Tasks view lists it.
fn resolve_new_todo_project(
    state: &AppState,
    raw: Option<&Value>,
    caller_thread_id: &str,
) -> Result<Value, ToolFailure> {
    match raw {
        Some(Value::Null) => Ok(Value::Null),
        Some(raw) => require_ordinary_project(state, raw).map(Value::from),
        None => {
            let caller = require_thread_shell(state, caller_thread_id)?;
            let project_id = caller["projectId"].as_str().unwrap_or_default();
            Ok(find_ordinary_project(state, project_id)?.map_or(Value::Null, Value::from))
        }
    }
}

/// TypeScript `saint_create_todo`.
fn create_todo(state: &AppState, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let request_id = required_string(args, "requestId")?;
    let project_id = resolve_new_todo_project(state, args.get("projectId"), &caller.thread_id)?;
    let mut fields = pick_sent_args(args, &["title", "notes", "priority", "dueDate"], &[]);
    fields.insert(
        "id".into(),
        json!(todo_id_for_request(&caller.thread_id, &request_id)),
    );
    fields.insert("projectId".into(), project_id);
    let input = todo_service::decode_create(&Value::Object(fields)).map_err(tool_error)?;
    let scope = super::caller_scope();
    let todo = todo_service::create(state, &input, scope.as_deref()).map_err(tool_error)?;
    // A retried create returns the stored to-do. A different title means the requestId was
    // reused for another to-do, which would otherwise vanish silently.
    if todo["title"] != input["title"] {
        return Err(format!(
            "requestId \"{request_id}\" already created the to-do \"{}\". Use a new requestId for a different to-do.",
            todo["title"].as_str().unwrap_or_default()
        )
        .into());
    }
    Ok(json!({ "todo": to_tool_todo(&todo, false) }))
}

/// TypeScript `saint_list_todos`.
fn list_todos(state: &AppState, args: &Value) -> ToolResult {
    let include_completed = read_bool(args, "includeCompleted")?.unwrap_or(false);
    let project_id = read_string(args, "projectId", false)?;
    let todo_id = read_string(args, "todoId", false)?;
    let scope = super::caller_scope();
    let all = todo_service::list(state, scope.as_deref()).map_err(tool_error)?;
    if let Some(todo_id) = todo_id {
        let todo = all
            .iter()
            .find(|t| t["id"] == todo_id.as_str())
            .ok_or_else(|| ToolFailure::from(format!("To-do \"{todo_id}\" was not found.")))?;
        return Ok(json!({ "todos": [to_tool_todo(todo, false)], "truncated": false }));
    }
    let matching: Vec<&Value> = all
        .iter()
        .filter(|t| include_completed || t["completedAt"].is_null())
        .filter(|t| {
            project_id
                .as_deref()
                .map_or(true, |p| t["projectId"].as_str() == Some(p))
        })
        .collect();
    Ok(json!({
        "todos": matching
            .iter()
            .take(MAX_LISTED_TODOS)
            .map(|t| to_tool_todo(t, true))
            .collect::<Vec<_>>(),
        "truncated": matching.len() > MAX_LISTED_TODOS,
    }))
}

/// TypeScript `saint_update_todo`: the chat link and its delegation stay with the user.
fn update_todo(state: &AppState, args: &Value) -> ToolResult {
    let todo_id = required_string(args, "todoId")?;
    let mut changes = pick_sent_args(
        args,
        &[
            "title",
            "notes",
            "priority",
            "dueDate",
            "projectId",
            "completed",
        ],
        &["dueDate", "projectId"],
    );
    if changes.is_empty() {
        return Err(
            "Nothing to update: send title, notes, priority, dueDate, projectId, or completed."
                .into(),
        );
    }
    if let Some(project) = changes.get("projectId").filter(|p| !p.is_null()).cloned() {
        changes.insert(
            "projectId".into(),
            json!(require_ordinary_project(state, &project)?),
        );
    }
    changes.insert("id".into(), json!(todo_id));
    let input = todo_service::decode_update(&Value::Object(changes)).map_err(tool_error)?;
    let scope = super::caller_scope();
    let todo = todo_service::update(state, &input, scope.as_deref()).map_err(tool_error)?;
    Ok(json!({ "todo": to_tool_todo(&todo, false) }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::features::tests::test_state;

    fn seed(state: &AppState) {
        let db = state.db.as_ref().unwrap().lock().unwrap();
        let now = "2026-12-20T00:00:00.000Z";
        db.upsert_project(
            "p-1",
            "project",
            "Docs",
            "/tmp/saint-docs",
            None,
            "[]",
            false,
            None,
            now,
            now,
        )
        .unwrap();
        db.upsert_thread(
            "t-1",
            "p-1",
            "Caller",
            r#"{"provider":"codex","model":"gpt-5.4"}"#,
            "approval-required",
            "default",
            None,
            None,
            "local",
            now,
            now,
        )
        .unwrap();
    }

    fn caller() -> GatewayCaller {
        GatewayCaller {
            thread_id: "t-1".into(),
            turn_id: Some("turn-1".into()),
        }
    }

    fn text(result: ToolResult) -> String {
        match result {
            Err(ToolFailure::Text(text)) => text,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_agent_adds_lists_and_edits_todos() {
        let (state, tmp) = test_state();
        seed(&state);
        let created = create_todo(
            &state,
            &caller(),
            &json!({ "requestId": "r1", "title": "Write docs", "notes": "n".repeat(600) }),
        )
        .unwrap();
        let todo = &created["todo"];
        assert_eq!(todo["id"], todo_id_for_request("t-1", "r1"));
        assert!(todo["id"].as_str().unwrap().starts_with("todo:"));
        assert_eq!(todo["projectId"], "p-1", "filed under the caller's project");
        assert_eq!(todo["completed"], false);
        assert!(todo.get("ownerClientId").is_none());
        // Same requestId: the same to-do; another title: refused.
        let retried = create_todo(
            &state,
            &caller(),
            &json!({ "requestId": "r1", "title": "Write docs" }),
        )
        .unwrap();
        assert_eq!(retried["todo"]["id"], todo["id"]);
        assert_eq!(
            text(create_todo(&state, &caller(), &json!({ "requestId": "r1", "title": "Other" }))),
            "requestId \"r1\" already created the to-do \"Write docs\". Use a new requestId for a different to-do."
        );
        assert_eq!(
            text(create_todo(
                &state,
                &caller(),
                &json!({ "requestId": "r2", "title": "x", "projectId": "nope" })
            )),
            "Project \"nope\" was not found. Use saint_list_projects, or pass null for a to-do with no project."
        );
        assert!(text(create_todo(
            &state,
            &caller(),
            &json!({ "requestId": "r3", "title": "x", "dueDate": "2026-02-30" })
        ))
        .starts_with("Invalid tool input: "));
        let loose = create_todo(
            &state,
            &caller(),
            &json!({ "requestId": "r4", "title": "Loose", "projectId": null }),
        )
        .unwrap();
        assert_eq!(loose["todo"]["projectId"], Value::Null);

        let listed = list_todos(&state, &json!({})).unwrap();
        assert_eq!(listed["todos"].as_array().unwrap().len(), 2);
        assert_eq!(listed["todos"][0]["notesTruncated"], true);
        assert_eq!(listed["todos"][0]["notes"].as_str().unwrap().len(), 500);
        let one = list_todos(&state, &json!({ "todoId": todo["id"] })).unwrap();
        assert_eq!(one["todos"][0]["notes"].as_str().unwrap().len(), 600);
        assert_eq!(
            text(list_todos(&state, &json!({ "todoId": "todo:none" }))),
            "To-do \"todo:none\" was not found."
        );

        let done =
            update_todo(&state, &json!({ "todoId": todo["id"], "completed": true })).unwrap();
        assert_eq!(done["todo"]["completed"], true);
        assert_eq!(
            list_todos(&state, &json!({ "projectId": "p-1" })).unwrap()["todos"],
            json!([])
        );
        assert_eq!(
            text(update_todo(&state, &json!({ "todoId": todo["id"] }))),
            "Nothing to update: send title, notes, priority, dueDate, projectId, or completed."
        );
        // The chat link is the user's to set.
        assert_eq!(
            text(update_todo(
                &state,
                &json!({ "todoId": todo["id"], "threadId": "t-9" })
            )),
            "Nothing to update: send title, notes, priority, dueDate, projectId, or completed."
        );
        assert_eq!(
            text(update_todo(
                &state,
                &json!({ "todoId": "todo:none", "title": "x" })
            )),
            "This task no longer exists."
        );
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn another_desktops_projects_threads_and_todos_do_not_exist() {
        let (state, tmp) = test_state();
        seed(&state);
        state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .connection()
            .execute(
                "UPDATE projection_projects SET owner_client_id = 'desk-a' WHERE project_id = 'p-1'",
                [],
            )
            .unwrap();
        let as_desk = |desk: &'static str, args: Value| {
            let state = state.clone();
            super::super::CALLER_SCOPE.scope(Some(desk.to_string()), async move {
                create_todo(&state, &caller(), &args)
            })
        };
        let mine = as_desk("desk-a", json!({ "requestId": "r1", "title": "Mine" }))
            .await
            .unwrap();
        assert_eq!(mine["todo"]["projectId"], "p-1");
        assert_eq!(
            text(as_desk("desk-b", json!({ "requestId": "r2", "title": "x", "projectId": "p-1" })).await),
            "Project \"p-1\" was not found. Use saint_list_projects, or pass null for a to-do with no project."
        );
        // The caller thread itself belongs to desk-a, so desk-b cannot even read it.
        assert_eq!(
            text(as_desk("desk-b", json!({ "requestId": "r3", "title": "x" })).await),
            "Thread \"t-1\" was not found."
        );
        let listed = super::super::CALLER_SCOPE
            .scope(Some("desk-b".to_string()), async {
                list_todos(&state, &json!({}))
            })
            .await
            .unwrap();
        assert_eq!(listed["todos"], json!([]));
        let _ = std::fs::remove_dir_all(tmp);
    }
}
