//! `orchestration.getTurnDiff` and `getFullThreadDiff` (TypeScript `CheckpointDiffQuery.ts`).

use std::path::PathBuf;

use serde_json::{json, Value};

use super::{resolve_thread_execution_context, RpcError};
use crate::{git_checkpoints as git, AppState};

pub(super) async fn load(state: &AppState, payload: &Value) -> Result<Value, RpcError> {
    let thread_id = payload["threadId"].as_str().unwrap_or_default();
    let from = payload["fromTurnCount"].as_i64().unwrap_or(0);
    let to = payload["toTurnCount"].as_i64().unwrap_or(0);
    let diff = if from == to {
        String::new()
    } else {
        between(state, thread_id, from, to, payload)
            .await
            .map_err(RpcError::new)?
    };
    Ok(json!({
        "threadId": thread_id,
        "fromTurnCount": from,
        "toTurnCount": to,
        "diff": diff,
    }))
}

async fn between(
    state: &AppState,
    thread_id: &str,
    from: i64,
    to: i64,
    payload: &Value,
) -> Result<String, String> {
    let missing = |turn: i64, detail: String| {
        format!("Checkpoint unavailable for thread {thread_id} turn {turn}: {detail}")
    };
    let checkpoints = {
        let db = state.db.as_ref().and_then(|db| db.lock().ok());
        let db = db.ok_or("Saint database is unavailable.")?;
        let thread = db.get_thread_shell_json(thread_id);
        if thread.map_err(|error| error.to_string())?.is_none() {
            return Err(format!("Thread '{thread_id}' not found."));
        }
        db.list_thread_checkpoints_json(thread_id)
            .map_err(|error| error.to_string())?
    };
    let count = |c: &Value| c["checkpointTurnCount"].as_i64().unwrap_or(0);
    let latest = checkpoints.iter().map(count).max().unwrap_or(0);
    if to > latest {
        return Err(missing(
            to,
            format!(
                "Turn diff range exceeds current turn count: requested {to}, current {latest}."
            ),
        ));
    }
    let at = |turn: i64| checkpoints.iter().find(|c| count(c) == turn);
    let name = |c: &Value| c["checkpointRef"].as_str().unwrap_or_default().to_string();
    let gone = |turn: i64| {
        missing(
            turn,
            format!("Checkpoint ref is unavailable for turn {turn}."),
        )
    };
    let target = at(to).ok_or_else(|| gone(to))?;
    let single = to == from + 1;
    let earlier = match from {
        0 => git::turn_ref(thread_id, 0),
        _ => name(at(from).ok_or_else(|| gone(from))?),
    };
    let unfinished = |c: Option<&Value>| c.is_some_and(|c| c["status"] == "missing");
    if !single && unfinished(at(from)) {
        return Err(missing(
            from,
            format!("Checkpoint diff is not available yet for turn {from}."),
        ));
    }
    let (_, _, _, cwd, _) = resolve_thread_execution_context(state, thread_id, payload);
    let cwd = cwd.map(PathBuf::from).ok_or_else(|| {
        format!("Workspace path missing for thread '{thread_id}' when computing turn diff.")
    })?;
    let ignore_whitespace = payload["ignoreWhitespace"].as_bool().unwrap_or(true);
    let start = git::turn_start_ref(thread_id, target["turnId"].as_str().unwrap_or_default());
    let target = name(target);
    let diff = tokio::task::spawn_blocking(move || {
        // One turn compares with the files it started from, not with the end of the one before:
        // the user may have edited some in between.
        let from = if single && git::exists(&cwd, &start) {
            start
        } else if from == 0 && !git::exists(&cwd, &earlier) {
            // Threads from before `turn/0` was recorded.
            "HEAD".to_string()
        } else {
            earlier
        };
        git::diff(&cwd, &from, &target, ignore_whitespace)
    })
    .await
    .map_err(|error| error.to_string())?;
    diff.ok_or_else(|| "Checkpoint ref is unavailable for diff operation.".to_string())
}
