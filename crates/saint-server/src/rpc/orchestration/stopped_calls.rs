//! Tool calls that the end of a turn cut off. Providers record such a call as rejected or
//! aborted, or not at all, as if it never ran, and a model that believes it does the work twice.

use super::*;

/// The newest calls one note names, and how much of each it shows.
const MAX_NAMED: usize = 5;
const MAX_CALL_CHARS: usize = 200;
/// The prompt hook that brings Claude the note along with one of its own commands.
pub(super) const HOOK: &str = "saint-stopped-calls";

/// Tells this turn which calls of earlier turns were cut off, unless a turn in between read that.
pub(super) fn tell(req: &mut LiveTurnRequest, provider: &str) {
    if req.woken.is_some() {
        return;
    }
    let calls = cut_off(req).unwrap_or_else(|error| {
        tracing::warn!(%error, "could not look for calls that were cut off");
        Vec::new()
    });
    let Some(note) = note(&calls) else { return };
    if !crate::harness_policy::is_native_slash_command(&req.prompt) {
        req.prompt = format!("{note}\n\n{}", req.prompt);
    } else if provider == "codex" {
        // Its app server takes a command as plain text.
        req.prompt = format!("{}\n\n{note}", req.prompt);
    } else {
        // A native command has to be the whole prompt.
        req.aside = Some(note);
    }
}

/// The newest first.
fn cut_off(req: &LiveTurnRequest) -> Result<Vec<String>, saint_sqlite::SqliteStoreError> {
    let Some(db) = req.state.db.as_ref().and_then(|db| db.lock().ok()) else {
        return Ok(Vec::new());
    };
    let mut calls = Vec::new();
    for turn in db.turns_before(&req.thread_id, &req.turn_id)? {
        if turn.cut_short {
            let rows = db.tool_rows(&req.thread_id, &turn.turn_id)?;
            calls.extend(crate::tool_rows::unsettled_calls(&rows).into_iter().rev());
        }
        // Not every command passes the note on, so the message after one says it again.
        let is_message = |prompt: &String| !crate::harness_policy::is_native_slash_command(prompt);
        if turn.answered && turn.prompt.as_ref().is_some_and(is_message) {
            break;
        }
    }
    Ok(calls)
}

pub(super) fn registration() -> Value {
    json!({ "hookCallbackIds": [HOOK] })
}

/// Claude is about to read a prompt. A message sent into the turn needs no note.
pub(super) fn respond(req: &LiveTurnRequest, request: &Value) -> Value {
    let prompt = request["input"]["prompt"].as_str().unwrap_or_default();
    match &req.aside {
        Some(note) if crate::harness_policy::is_native_slash_command(prompt) => json!({
            "hookSpecificOutput": { "hookEventName": "UserPromptSubmit", "additionalContext": note }
        }),
        _ => json!({}),
    }
}

/// `calls` are the newest first.
fn note(calls: &[String]) -> Option<String> {
    if calls.is_empty() {
        return None;
    }
    let mut lines: Vec<String> = calls
        .iter()
        .take(MAX_NAMED)
        .map(|call| {
            let line = call.split_whitespace().collect::<Vec<_>>().join(" ");
            match line.char_indices().nth(MAX_CALL_CHARS) {
                Some((end, _)) => format!("- {}…", &line[..end]),
                None => format!("- {line}"),
            }
        })
        .collect();
    if calls.len() > MAX_NAMED {
        lines.push(format!("- and {} earlier", calls.len() - MAX_NAMED));
    }
    Some(format!(
        "<stopped_calls>\nAn earlier turn of this conversation ended before these tool calls reported \
         a result. The history may call them rejected or aborted, or leave them out, but their \
         outcome is unknown: each may have run, in full or in part, and what it started may still \
         be running. Check the state before you repeat one or rely on it.\n{}\n</stopped_calls>",
        lines.join("\n")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_note_names_the_newest_calls_in_short() {
        assert_eq!(note(&[]), None);
        let calls: Vec<String> = (0..7).map(|n| format!("Bash: step {n}\n  next")).collect();
        let text = note(&calls).unwrap();
        assert!(
            text.contains("\n- Bash: step 0 next\n") && !text.contains("step 5"),
            "{text}"
        );
        assert!(text.contains("\n- and 2 earlier\n"), "{text}");
        let long = note(&["ệ".repeat(500)]).unwrap();
        assert!(
            long.contains(&format!("- {}…\n", "ệ".repeat(MAX_CALL_CHARS))),
            "{long}"
        );
    }
}
