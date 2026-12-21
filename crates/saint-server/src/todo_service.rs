//! The user's to-dos (TypeScript `todo/Layers/TodoService.ts`, `@saint/shared/todo` and the
//! `todo.ts` contract schemas). The `todo.*` RPCs and the agent gateway's to-do tools share it.
//!
//! On a client-scoped server each remote desktop sees and changes only its own to-dos.

use serde_json::{json, Map, Value};

use crate::AppState;

const TODO_TITLE_MAX_LENGTH: usize = 500;
const TODO_NOTES_MAX_LENGTH: usize = 10_000;
const TODO_PRIORITIES: [&str; 5] = ["none", "low", "medium", "high", "urgent"];
const TODO_UPDATE_MAX_ATTEMPTS: usize = 3;
const CHAT_OWNED_ELSEWHERE_MESSAGE: &str = "That chat is already working on another task.";

/// A to-do failure, with TypeScript's user-facing message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TodoError {
    /// The request does not match the contract schema.
    Invalid(String),
    /// `TodoServiceError`.
    Service(String),
}

fn service(message: &str) -> TodoError {
    TodoError::Service(message.to_string())
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `Schema.Trim` then non-empty: an id, a title.
fn trimmed_non_empty(value: &Value, field: &str) -> Result<String, TodoError> {
    let text = value
        .as_str()
        .ok_or_else(|| TodoError::Invalid(format!("Expected a string for \"{field}\".")))?
        .trim();
    if text.is_empty() {
        return Err(TodoError::Invalid(format!(
            "Expected a non-empty value for \"{field}\"."
        )));
    }
    Ok(text.to_string())
}

fn title(value: &Value) -> Result<String, TodoError> {
    let title = trimmed_non_empty(value, "title")?;
    if utf16_len(&title) > TODO_TITLE_MAX_LENGTH {
        return Err(TodoError::Invalid(format!(
            "Expected \"title\" to have at most {TODO_TITLE_MAX_LENGTH} characters."
        )));
    }
    Ok(title)
}

fn notes(value: &Value) -> Result<String, TodoError> {
    let notes = value
        .as_str()
        .ok_or_else(|| TodoError::Invalid("Expected a string for \"notes\".".into()))?;
    if utf16_len(notes) > TODO_NOTES_MAX_LENGTH {
        return Err(TodoError::Invalid(format!(
            "Expected \"notes\" to have at most {TODO_NOTES_MAX_LENGTH} characters."
        )));
    }
    Ok(notes.to_string())
}

fn priority(value: &Value) -> Result<String, TodoError> {
    value
        .as_str()
        .filter(|p| TODO_PRIORITIES.contains(p))
        .map(ToString::to_string)
        .ok_or_else(|| {
            TodoError::Invalid(
                "Expected \"priority\" to be \"none\", \"low\", \"medium\", \"high\" or \"urgent\"."
                    .into(),
            )
        })
}

/// `TodoDueDate`: `YYYY-MM-DD` naming a real calendar day.
fn due_date(value: &Value) -> Result<String, TodoError> {
    let invalid = || TodoError::Invalid("Expected \"dueDate\" to be a YYYY-MM-DD day.".into());
    let text = value.as_str().ok_or_else(invalid)?;
    let shaped = text.len() == 10
        && text.bytes().enumerate().all(|(i, b)| {
            if i == 4 || i == 7 {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        });
    if !shaped || chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").is_err() {
        return Err(invalid());
    }
    Ok(text.to_string())
}

/// An optional field: absent, or decoded; `nullable` fields also accept null.
fn optional(
    payload: &Value,
    key: &str,
    nullable: bool,
    decode: impl Fn(&Value) -> Result<String, TodoError>,
) -> Result<Option<Value>, TodoError> {
    match payload.get(key) {
        None => Ok(None),
        Some(Value::Null) if nullable => Ok(Some(Value::Null)),
        Some(value) => decode(value).map(|v| Some(json!(v))),
    }
}

fn require_object(payload: &Value) -> Result<&Map<String, Value>, TodoError> {
    payload
        .as_object()
        .ok_or_else(|| TodoError::Invalid("Expected an object.".into()))
}

/// `TodoCreateInput`, with its defaults filled in.
pub(crate) fn decode_create(payload: &Value) -> Result<Value, TodoError> {
    let object = require_object(payload)?;
    let id = trimmed_non_empty(object.get("id").unwrap_or(&Value::Null), "id")?;
    let title = title(object.get("title").unwrap_or(&Value::Null))?;
    let entity = |v: &Value| trimmed_non_empty(v, "projectId");
    Ok(json!({
        "id": id,
        "title": title,
        "notes": optional(payload, "notes", false, notes)?.unwrap_or(json!("")),
        "priority": optional(payload, "priority", false, priority)?.unwrap_or(json!("none")),
        "projectId": optional(payload, "projectId", true, entity)?.unwrap_or(Value::Null),
        "dueDate": optional(payload, "dueDate", true, due_date)?.unwrap_or(Value::Null),
    }))
}

/// Decodes one field of a request.
type FieldDecoder<'a> = dyn Fn(&Value) -> Result<String, TodoError> + 'a;

/// `TodoUpdateInput`: only the sent fields, decoded.
pub(crate) fn decode_update(payload: &Value) -> Result<Value, TodoError> {
    let object = require_object(payload)?;
    let mut patch = Map::new();
    patch.insert(
        "id".into(),
        json!(trimmed_non_empty(
            object.get("id").unwrap_or(&Value::Null),
            "id"
        )?),
    );
    let entity = |field: &'static str| move |v: &Value| trimmed_non_empty(v, field);
    let fields: [(&str, bool, &FieldDecoder); 8] = [
        ("title", false, &title),
        ("notes", false, &notes),
        ("priority", false, &priority),
        ("projectId", true, &entity("projectId")),
        ("dueDate", true, &due_date),
        ("threadId", true, &entity("threadId")),
        (
            "delegationBaseTurnId",
            true,
            &entity("delegationBaseTurnId"),
        ),
        ("expectedThreadId", true, &entity("expectedThreadId")),
    ];
    for (key, nullable, decode) in fields {
        if let Some(value) = optional(payload, key, nullable, decode)? {
            patch.insert(key.into(), value);
        }
    }
    match object.get("completed") {
        None => {}
        Some(Value::Bool(done)) => {
            patch.insert("completed".into(), json!(done));
        }
        Some(_) => {
            return Err(TodoError::Invalid(
                "Expected a boolean for \"completed\".".into(),
            ))
        }
    }
    Ok(Value::Object(patch))
}

fn iso_now() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// TypeScript `nextTodoUpdatedAt`: keeps `updatedAt` strictly increasing so clients can merge
/// events by it.
fn next_updated_at(previous: &str) -> String {
    let candidate = chrono::Utc::now();
    match chrono::DateTime::parse_from_rfc3339(previous) {
        Ok(previous) if candidate.timestamp_millis() <= previous.timestamp_millis() => {
            (previous.with_timezone(&chrono::Utc) + chrono::Duration::milliseconds(1))
                .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                .to_string()
        }
        _ => candidate.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
    }
}

/// TypeScript `applyTodoPatch`.
fn apply_patch(todo: &Value, patch: &Value, updated_at: &str) -> Value {
    let mut next = todo.clone();
    let completed_at = match patch.get("completed").and_then(Value::as_bool) {
        None => todo["completedAt"].clone(),
        Some(true) if todo["completedAt"].is_null() => json!(updated_at),
        Some(true) => todo["completedAt"].clone(),
        Some(false) => Value::Null,
    };
    for key in [
        "title",
        "notes",
        "priority",
        "projectId",
        "dueDate",
        "threadId",
    ] {
        if let Some(value) = patch.get(key) {
            next[key] = value.clone();
        }
    }
    let relinks = patch
        .get("threadId")
        .is_some_and(|thread| *thread != todo["threadId"]);
    if relinks {
        next["linkedAt"] = if patch["threadId"].is_null() {
            Value::Null
        } else {
            json!(updated_at)
        };
    }
    // A new link without its own base turn has none: the old one described another chat.
    if let Some(base) = patch.get("delegationBaseTurnId") {
        next["delegationBaseTurnId"] = base.clone();
    } else if relinks {
        next["delegationBaseTurnId"] = Value::Null;
    }
    next["completedAt"] = completed_at;
    next["updatedAt"] = json!(updated_at);
    next
}

/// TypeScript `isVisibleToClient`.
fn visible(scope: Option<&str>, todo: &Value) -> bool {
    scope.map_or(true, |scope| todo["ownerClientId"].as_str() == Some(scope))
}

fn with_db<T>(
    state: &AppState,
    failure: &str,
    read: impl FnOnce(&saint_sqlite::SqliteStore) -> Result<T, saint_sqlite::SqliteStoreError>,
) -> Result<T, TodoError> {
    let db = state.db.as_ref().ok_or_else(|| service(failure))?;
    let db = db.lock().map_err(|_| service(failure))?;
    read(&db).map_err(|error| {
        tracing::warn!(%error, "todo storage failed");
        service(failure)
    })
}

fn publish(state: &AppState, event: Value) {
    let _ = state.events.todos.send(event);
}

/// The to-dos the caller may see, oldest first.
pub(crate) fn list(state: &AppState, scope: Option<&str>) -> Result<Vec<Value>, TodoError> {
    let todos = with_db(state, "Failed to list tasks.", |db| db.list_todos_json())?;
    Ok(todos.into_iter().filter(|t| visible(scope, t)).collect())
}

/// Stores a decoded `TodoCreateInput`. A retried create returns the stored to-do unchanged.
pub(crate) fn create(
    state: &AppState,
    input: &Value,
    scope: Option<&str>,
) -> Result<Value, TodoError> {
    const FAILED: &str = "Failed to create the task.";
    let now = iso_now();
    let todo = json!({
        "id": input["id"],
        "title": input["title"],
        "notes": input["notes"].as_str().unwrap_or(""),
        "priority": input["priority"].as_str().unwrap_or("none"),
        "projectId": input["projectId"],
        "dueDate": input["dueDate"],
        "threadId": Value::Null,
        "delegationBaseTurnId": Value::Null,
        "linkedAt": Value::Null,
        "completedAt": Value::Null,
        "createdAt": now,
        "updatedAt": now,
        "ownerClientId": scope,
    });
    if let Some(inserted) = with_db(state, FAILED, |db| db.insert_todo(&todo))? {
        publish(
            state,
            json!({ "type": "todo-upserted", "todo": inserted.clone() }),
        );
        return Ok(inserted);
    }
    let id = input["id"].as_str().unwrap_or_default();
    match with_db(state, FAILED, |db| db.get_todo_json(id))? {
        Some(existing) if visible(scope, &existing) => Ok(existing),
        _ => Err(service("The task was not saved.")),
    }
}

/// The unique index on open to-dos' `thread_id` refused a save: a concurrent claim won.
fn is_chat_ownership_conflict(error: &saint_sqlite::SqliteStoreError) -> bool {
    let text = error.to_string();
    text.contains("idx_todos_open_thread") || text.contains("todos.thread_id")
}

/// Applies a decoded `TodoUpdateInput`, retrying when the to-do changed under it.
pub(crate) fn update(
    state: &AppState,
    input: &Value,
    scope: Option<&str>,
) -> Result<Value, TodoError> {
    const FAILED: &str = "Failed to update the task.";
    let id = input["id"].as_str().unwrap_or_default();
    for _ in 0..TODO_UPDATE_MAX_ATTEMPTS {
        let current = match with_db(state, FAILED, |db| db.get_todo_json(id))? {
            Some(current) if visible(scope, &current) => current,
            _ => return Err(service("This task no longer exists.")),
        };
        if let Some(expected) = input.get("expectedThreadId") {
            if current["threadId"] != *expected {
                return Err(service(
                    "This task was delegated somewhere else in the meantime.",
                ));
            }
        }
        let current_updated_at = current["updatedAt"].as_str().unwrap_or_default();
        let patched = apply_patch(&current, input, &next_updated_at(current_updated_at));
        // One chat works on one open to-do: both would read the same turns as theirs.
        // Checked on the result, so reopening a done to-do counts as well as linking.
        let links_newly = patched["threadId"] != current["threadId"];
        let reopens = !current["completedAt"].is_null() && patched["completedAt"].is_null();
        let mut next = patched.clone();
        if !patched["threadId"].is_null()
            && patched["completedAt"].is_null()
            && (links_newly || reopens)
        {
            let owners = with_db(state, FAILED, |db| db.list_todos_json())?;
            let owned_elsewhere = owners.iter().any(|todo| {
                todo["id"] != current["id"]
                    && todo["threadId"] == patched["threadId"]
                    && todo["completedAt"].is_null()
            });
            if owned_elsewhere && links_newly {
                return Err(service(CHAT_OWNED_ELSEWHERE_MESSAGE));
            }
            // Reopening keeps the to-do but gives up a chat another to-do now works in.
            if owned_elsewhere {
                next["threadId"] = Value::Null;
                next["delegationBaseTurnId"] = Value::Null;
                next["linkedAt"] = Value::Null;
            }
        }
        let db = state.db.as_ref().ok_or_else(|| service(FAILED))?;
        let saved = db
            .lock()
            .map_err(|_| service(FAILED))?
            .save_todo(&next, current_updated_at);
        match saved {
            Ok(Some(saved)) => {
                publish(
                    state,
                    json!({ "type": "todo-upserted", "todo": saved.clone() }),
                );
                return Ok(saved);
            }
            Ok(None) => {}
            // A claim of the same chat landed after the ownership read. A reopen keeps the
            // to-do: retry, and the next read drops the link. A new link fails.
            Err(error) if is_chat_ownership_conflict(&error) => {
                if links_newly {
                    return Err(service(CHAT_OWNED_ELSEWHERE_MESSAGE));
                }
            }
            Err(error) => {
                tracing::warn!(%error, "todo update failed");
                return Err(service(FAILED));
            }
        }
    }
    Err(service(
        "The task changed while it was being saved. Try again.",
    ))
}

/// Deletes a to-do the caller may see; another desktop's to-do is left alone.
pub(crate) fn delete(state: &AppState, id: &str, scope: Option<&str>) -> Result<(), TodoError> {
    const FAILED: &str = "Failed to delete the task.";
    if let Some(current) = with_db(state, FAILED, |db| db.get_todo_json(id))? {
        if !visible(scope, &current) {
            return Ok(());
        }
    }
    with_db(state, FAILED, |db| db.delete_todo(id))?;
    publish(state, json!({ "type": "todo-deleted", "todoId": id }));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> AppState {
        AppState::with_db(None, None)
    }

    #[test]
    fn create_is_idempotent_and_scoped() {
        let state = state();
        let input = decode_create(&json!({ "id": " td-1 ", "title": "  Buy milk " })).unwrap();
        assert_eq!(input["id"], "td-1");
        assert_eq!(input["title"], "Buy milk");
        assert_eq!(input["priority"], "none");
        let first = create(&state, &input, None).unwrap();
        let retried = create(
            &state,
            &decode_create(&json!({ "id": "td-1", "title": "Other" })).unwrap(),
            None,
        )
        .unwrap();
        assert_eq!(retried, first, "a retry returns the stored to-do");
        assert_eq!(
            create(&state, &input, Some("desktop-b")).unwrap_err(),
            service("The task was not saved.")
        );
        assert!(list(&state, Some("desktop-b")).unwrap().is_empty());
        assert_eq!(list(&state, None).unwrap().len(), 1);
        // Another desktop can neither change nor delete it.
        let patch = decode_update(&json!({ "id": "td-1", "title": "Mine" })).unwrap();
        assert_eq!(
            update(&state, &patch, Some("desktop-b")).unwrap_err(),
            service("This task no longer exists.")
        );
        delete(&state, "td-1", Some("desktop-b")).unwrap();
        assert_eq!(list(&state, None).unwrap().len(), 1);
    }

    #[test]
    fn decoding_follows_the_contract() {
        for bad in [
            json!({ "id": "a", "title": "   " }),
            json!({ "id": "a", "title": "x".repeat(501) }),
            json!({ "id": "a", "title": "t", "priority": "p0" }),
            json!({ "id": "a", "title": "t", "dueDate": "2026-02-31" }),
            json!({ "id": "a", "title": "t", "dueDate": "2026-2-03" }),
            json!({ "id": "a", "title": "t", "notes": "n".repeat(10_001) }),
        ] {
            assert!(
                matches!(decode_create(&bad), Err(TodoError::Invalid(_))),
                "{bad}"
            );
        }
        let patch =
            decode_update(&json!({ "id": "a", "dueDate": null, "completed": true })).unwrap();
        assert_eq!(
            patch,
            json!({ "id": "a", "dueDate": null, "completed": true })
        );
        assert!(decode_update(&json!({ "id": "a", "completed": "yes" })).is_err());
    }

    #[test]
    fn one_chat_works_on_one_open_todo() {
        let state = state();
        for id in ["a", "b"] {
            create(
                &state,
                &decode_create(&json!({ "id": id, "title": id })).unwrap(),
                None,
            )
            .unwrap();
        }
        let link = |id: &str| decode_update(&json!({ "id": id, "threadId": "chat-1" })).unwrap();
        let linked = update(&state, &link("a"), None).unwrap();
        assert_eq!(linked["threadId"], "chat-1");
        assert!(linked["linkedAt"].is_string());
        assert_eq!(
            update(&state, &link("b"), None).unwrap_err(),
            service(CHAT_OWNED_ELSEWHERE_MESSAGE)
        );
        // Done, the chat is free; reopening the first then gives up the link.
        update(
            &state,
            &decode_update(&json!({ "id": "a", "completed": true })).unwrap(),
            None,
        )
        .unwrap();
        update(&state, &link("b"), None).unwrap();
        let reopened = update(
            &state,
            &decode_update(&json!({ "id": "a", "completed": false })).unwrap(),
            None,
        )
        .unwrap();
        assert_eq!(reopened["threadId"], Value::Null);
        assert_eq!(reopened["completedAt"], Value::Null);
        let stale =
            decode_update(&json!({ "id": "b", "title": "x", "expectedThreadId": null })).unwrap();
        assert_eq!(
            update(&state, &stale, None).unwrap_err(),
            service("This task was delegated somewhere else in the meantime.")
        );
    }

    #[test]
    fn updated_at_strictly_increases() {
        let future = "2999-01-01T00:00:00.000Z";
        assert_eq!(next_updated_at(future), "2999-01-01T00:00:00.001Z");
        assert_ne!(next_updated_at("not a time"), "not a time");
    }
}
