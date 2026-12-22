//! `thread.checkpoint.revert` (TypeScript `CheckpointReactor.ts`, `handleRevertRequested`).
//!
//! Scope `files` takes back the file changes of one turn and keeps the conversation. Scope
//! `thread` puts the whole checkout back to a checkpoint and drops the newer turns. When either
//! cannot be done, nothing changes and a `checkpoint.revert.failed` activity says why.

use std::{path::PathBuf, sync::Arc};

use serde_json::{json, Value};

use super::{
    emit_activity, emit_domain_event, emit_shell_thread_upserted, forget_claude_session, now_iso,
    record_command_receipt, resolve_thread_execution_context, thread_metadata::require_thread,
};
use crate::{
    attachment_cleanup::{self, Release},
    git_checkpoints as git,
    rpc::RpcError,
    AppState,
};

struct Revert<'a> {
    state: &'a Arc<AppState>,
    thread_id: &'a str,
    turn_count: i64,
    command_id: Option<&'a str>,
}

fn count(checkpoint: &Value) -> i64 {
    checkpoint["checkpointTurnCount"].as_i64().unwrap_or(0)
}

fn name(checkpoint: &Value) -> String {
    let name = checkpoint["checkpointRef"].as_str();
    name.unwrap_or_default().to_string()
}

fn turn_id(checkpoint: &Value) -> String {
    let id = checkpoint["turnId"].as_str();
    id.unwrap_or_default().to_string()
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let done = tokio::task::spawn_blocking(work).await;
    done.map_err(|error| error.to_string())?
}

pub(super) async fn dispatch(
    state: &Arc<AppState>,
    payload: &Value,
    command_id: Option<&str>,
    now: &str,
) -> Result<Value, RpcError> {
    let thread_id = payload["threadId"]
        .as_str()
        .ok_or_else(|| RpcError::new("Missing threadId."))?;
    let turn_count = payload["turnCount"]
        .as_i64()
        .ok_or_else(|| RpcError::new("Missing turnCount."))?;
    let files = payload["scope"] == "files";
    require_thread(state, "thread.checkpoint.revert", thread_id, false)?;
    // Turns that start wait for this, and see the files as the revert left them.
    let _alone = state.turn_checkouts.reverting.lock().await;
    if state.turn_runtime.has_active_turn(thread_id).await {
        return Err(RpcError::with_code(
            format!(
                "Thread '{thread_id}' has an active turn. Interrupt the current turn before \
                 reverting checkpoints."
            ),
            "ORCHESTRATION_COMMAND_REJECTED",
        ));
    }
    let requested = json!({
        "threadId": thread_id,
        "turnCount": turn_count,
        "scope": if files { "files" } else { "thread" },
        "createdAt": now,
    });
    let kind = "thread.checkpoint-revert-requested";
    let mut sequence = emit_domain_event(state, "thread", thread_id, kind, command_id, requested);
    let revert = Revert {
        state,
        thread_id,
        turn_count,
        command_id,
    };
    let done = match revert.checkout(payload).await {
        Err(detail) => Err(detail),
        Ok((cwd, checkpoints)) if files => revert.files(cwd, checkpoints).await,
        Ok((cwd, checkpoints)) => revert.thread(cwd, checkpoints).await,
    };
    match done {
        Ok(done) => sequence = done,
        Err(detail) => {
            let turn = revert.turn_of_failure();
            let payload = json!({ "turnCount": turn_count, "detail": detail });
            let (kind, summary) = ("checkpoint.revert.failed", "Checkpoint revert failed");
            emit_activity(state, thread_id, &turn, "error", kind, summary, payload);
        }
    }
    emit_shell_thread_upserted(state, thread_id, sequence);
    record_command_receipt(state, command_id, "thread", thread_id, sequence);
    Ok(json!({ "sequence": sequence }))
}

impl Revert<'_> {
    fn checkpoints(&self) -> Vec<Value> {
        let db = self.state.db.as_ref().and_then(|db| db.lock().ok());
        db.and_then(|db| db.list_thread_checkpoints_json(self.thread_id).ok())
            .unwrap_or_default()
    }

    fn turn_of_failure(&self) -> String {
        let checkpoints = self.checkpoints();
        let turn = checkpoints.iter().find(|c| count(c) == self.turn_count);
        turn.map(turn_id).unwrap_or_default()
    }

    /// The folder to change and the thread's checkpoints, once nobody works in the folder.
    async fn checkout(&self, payload: &Value) -> Result<(PathBuf, Vec<Value>), String> {
        let checkpoints = self.checkpoints();
        let current = checkpoints.iter().map(count).max().unwrap_or(0);
        if self.turn_count > current {
            return Err(format!(
                "Checkpoint turn count {} exceeds current turn count {current}.",
                self.turn_count
            ));
        }
        let (_, _, _, cwd, _) =
            resolve_thread_execution_context(self.state, self.thread_id, payload);
        let missing = if payload["scope"] == "files" {
            "No git workspace is available for file Undo."
        } else {
            "No git workspace is available for this thread's checkpoints."
        };
        let cwd = cwd.map(PathBuf::from).ok_or(missing)?;
        let busy = self.state.turn_checkouts.folders();
        blocking(move || {
            if !git::is_repository(&cwd) {
                return Err(missing.to_string());
            }
            let root = git::checkout_root(&cwd);
            if busy.iter().any(|busy| git::checkout_root(busy) == root) {
                return Err(
                    "Another thread is working in this workspace. Stop its active turn \
                            before undoing changes."
                        .to_string(),
                );
            }
            Ok((cwd, checkpoints))
        })
        .await
    }

    async fn files(&self, cwd: PathBuf, checkpoints: Vec<Value>) -> Result<i64, String> {
        let thread = self.thread_id.to_string();
        let managed = |c: &Value| git::is_turn_ref(&name(c), &thread);
        let undoable = |c: &&Value| {
            c["status"] == "ready"
                && c["files"].as_array().is_some_and(|f| !f.is_empty())
                && managed(c)
        };
        let turn = self.turn_count;
        let target = checkpoints
            .iter()
            .filter(undoable)
            .find(|c| count(c) == turn)
            .ok_or_else(|| {
                format!("File changes for turn {turn} are unavailable or already undone.")
            })?
            .clone();
        if checkpoints.iter().filter(undoable).any(|c| count(c) > turn) {
            return Err("Undo newer file changes before undoing this turn.".to_string());
        }
        let later: Vec<Value> = checkpoints
            .iter()
            .filter(|c| count(c) > turn && managed(c))
            .cloned()
            .collect();
        let before = checkpoints.iter().find(|c| count(c) == turn - 1).map(name);
        let (target_name, target_turn) = (name(&target), turn_id(&target));
        blocking(move || {
            let start_of = |c: &Value| git::turn_start_ref(&thread, &turn_id(c));
            // Without a start, a later turn may hold edits nobody can tell apart from its own.
            if later.iter().any(|c| !git::exists(&cwd, &start_of(c))) {
                return Err(
                    "File Undo is unavailable because a later turn has no exact initial \
                            checkpoint. Revert the thread to this checkpoint instead."
                        .to_string(),
                );
            }
            let start = git::turn_start_ref(&thread, &target_turn);
            let from = if git::exists(&cwd, &start) {
                start
            } else if turn == 1 {
                git::turn_ref(&thread, 0)
            } else {
                before
                    .ok_or_else(|| format!("Starting checkpoint for turn {turn} is unavailable."))?
            };
            if !git::exists(&cwd, &from) || !git::exists(&cwd, &target_name) {
                return Err(format!(
                    "Filesystem checkpoints for turn {turn} are unavailable."
                ));
            }
            git::undo_changes(&cwd, &from, &target_name)?;
            // The turn, and the later ones that changed nothing, now end with these files.
            git::capture(&cwd, &target_name, &Default::default())?;
            for checkpoint in &later {
                git::copy(&cwd, &target_name, &name(checkpoint))?;
                git::copy(&cwd, &target_name, &start_of(checkpoint))?;
            }
            Ok(())
        })
        .await?;
        if let Some(db) = self.state.db.as_ref().and_then(|db| db.lock().ok()) {
            db.clear_checkpoint_files(self.thread_id, &turn_id(&target))
                .map_err(|error| error.to_string())?;
        }
        let mut payload = target;
        payload["threadId"] = json!(self.thread_id);
        payload["files"] = json!([]);
        payload["preserveLatestTurn"] = json!(true);
        if let Some(fields) = payload.as_object_mut() {
            fields.remove("startedAt");
        }
        Ok(self.emit("thread.turn-diff-completed", payload))
    }

    async fn thread(&self, cwd: PathBuf, checkpoints: Vec<Value>) -> Result<i64, String> {
        let turn = self.turn_count;
        let target = match turn {
            0 => git::turn_ref(self.thread_id, 0),
            _ => checkpoints
                .iter()
                .find(|c| count(c) == turn)
                .map(name)
                .ok_or_else(|| {
                    format!("Checkpoint ref for turn {turn} is unavailable in read model.")
                })?,
        };
        let rescue = git::rescue_ref(self.thread_id);
        let (dir, kept) = (cwd.clone(), rescue.clone());
        blocking(move || {
            if !git::exists(&dir, &target) {
                return Err(format!(
                    "Filesystem checkpoint is unavailable for turn {turn}."
                ));
            }
            git::restore_with_rescue(&dir, &target, &kept)
        })
        .await?;
        self.drop_newer_turns().map_err(|error| {
            format!(
                "{error} The workspace was already reverted; the pre-revert snapshot is kept at \
                 {rescue}."
            )
        })?;
        forget_claude_session(self.state, self.thread_id);
        let payload = json!({
            "threadId": self.thread_id, "turnCount": turn, "scope": "thread", "createdAt": now_iso(),
        });
        let sequence = self.emit("thread.reverted", payload);
        attachment_cleanup::release(self.state, self.thread_id, Release::Unused);
        let mut stale = vec![rescue];
        for checkpoint in checkpoints.iter().filter(|c| count(c) > turn) {
            stale.push(git::turn_start_ref(self.thread_id, &turn_id(checkpoint)));
            if git::is_turn_ref(&name(checkpoint), self.thread_id) {
                stale.push(name(checkpoint));
            }
        }
        let _ = tokio::task::spawn_blocking(move || git::delete(&cwd, &stale)).await;
        Ok(sequence)
    }

    fn drop_newer_turns(&self) -> Result<(), saint_sqlite::SqliteStoreError> {
        let Some(db) = self.state.db.as_ref().and_then(|db| db.lock().ok()) else {
            return Ok(());
        };
        let (thread, turn) = (self.thread_id, self.turn_count);
        let started = db.turn_messages(thread)?;
        let removed = db.delete_checkpoints_after(thread, turn)?;
        if !removed.is_empty() {
            let messages = db.list_thread_messages_json(thread)?;
            let messages = messages_of(&messages, &removed, &started);
            db.delete_thread_messages_by_ids(thread, &messages)?;
            db.delete_thread_activities_by_turn_ids(thread, &removed)?;
        }
        db.clear_provider_session_runtime(thread)
    }

    fn emit(&self, kind: &str, payload: Value) -> i64 {
        emit_domain_event(
            self.state,
            "thread",
            self.thread_id,
            kind,
            self.command_id,
            payload,
        )
    }
}

/// What was said in the removed turns: the answers, the messages that started them, and what
/// the user added while they ran.
fn messages_of(
    messages: &[Value],
    removed: &[String],
    started: &[(String, String)],
) -> Vec<String> {
    let is_removed = |turn: &str| removed.iter().any(|id| id == turn);
    let mut within = false;
    let mut found = Vec::new();
    for message in messages {
        let id = message["id"].as_str().unwrap_or_default();
        let turn = started.iter().find(|(_, message)| message == id);
        let turn = message["turnId"]
            .as_str()
            .or(turn.map(|(turn, _)| turn.as_str()));
        let gone = match turn {
            Some(turn) => is_removed(turn),
            None => within && message["role"] == "user",
        };
        within |= gone;
        if gone {
            found.push(id.to_string());
        }
    }
    found
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::{
        claude_live::tests::{fixture, Fixture, THREAD},
        dispatch_command,
    };
    use super::*;

    fn repo() -> Fixture {
        let f = fixture();
        git_in(&f, &["init", "-q"]);
        std::fs::write(f.root.join("ws/a.txt"), "mine\n").unwrap();
        f
    }

    fn git_in(f: &Fixture, args: &[&str]) {
        let mut cmd = std::process::Command::new("git");
        let ran = cmd.current_dir(f.root.join("ws")).args(args).output();
        assert!(ran.unwrap().status.success(), "{args:?}");
    }

    /// A turn that writes its prompt into `made.md`.
    async fn turn(f: &Fixture, prompt: &str) {
        let done = f.turns_completed();
        f.send(prompt, json!({})).await;
        f.wait(prompt, |f| f.turns_completed() > done).await;
        let checkouts = &f.state.turn_checkouts;
        f.wait("the checkout", |_| checkouts.folders().is_empty())
            .await;
    }

    async fn revert(f: &Fixture, turn_count: i64, scope: &str) -> Option<String> {
        let failed = f.payloads("checkpoint.revert.failed").len();
        let command = json!({
            "type": "thread.checkpoint.revert", "commandId": uuid::Uuid::new_v4().to_string(),
            "threadId": THREAD, "turnCount": turn_count, "scope": scope, "createdAt": now_iso(),
        });
        dispatch_command(f.state.clone(), command).await.unwrap();
        let failure = f.payloads("checkpoint.revert.failed").get(failed).cloned();
        failure.map(|payload| payload["detail"].as_str().unwrap().to_string())
    }

    fn made(f: &Fixture) -> Option<String> {
        std::fs::read_to_string(f.root.join("ws/made.md")).ok()
    }

    fn messages(f: &Fixture) -> usize {
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        db.list_thread_messages_json(THREAD).unwrap().len()
    }

    #[tokio::test]
    async fn file_undo_keeps_the_conversation() {
        let f = repo();
        turn(&f, "save-file 1").await;
        turn(&f, "save-file 2").await;
        turn(&f, "only words").await;
        let said = messages(&f);
        let refused = revert(&f, 1, "files").await.unwrap();
        assert_eq!(refused, "Undo newer file changes before undoing this turn.");
        let diff = |from: i64, to: i64| {
            let state = f.state.clone();
            async move {
                let input = json!({ "threadId": THREAD, "fromTurnCount": from, "toTurnCount": to });
                super::super::turn_diff::load(&state, &input).await
            }
        };
        let shown = diff(1, 2).await.unwrap()["diff"].to_string();
        assert!(shown.contains("-save-file 1") && shown.contains("+save-file 2"));
        assert!(!diff(0, 3).await.unwrap()["diff"]
            .to_string()
            .contains("a.txt"));
        assert!(diff(0, 4).await.is_err());
        assert_eq!(revert(&f, 2, "files").await, None);
        assert_eq!(made(&f).unwrap(), "save-file 1");
        assert!(revert(&f, 2, "files")
            .await
            .unwrap()
            .contains("already undone"));
        assert_eq!(revert(&f, 1, "files").await, None);
        assert_eq!(made(&f), None);
        assert_eq!(messages(&f), said);
        let kept = std::fs::read_to_string(f.root.join("ws/a.txt")).unwrap();
        assert_eq!(kept, "mine\n");
    }

    #[test]
    fn a_removed_turn_takes_its_messages_along() {
        let said = |id: &str, role: &str, turn: Option<&str>| json!({ "id": id, "role": role, "turnId": turn });
        let messages = [
            said("m1", "user", None),
            said("steer1", "user", None),
            said("m2", "user", None),
            said("a1", "assistant", Some("turn-1")),
            said("steer2", "user", None),
            said("a2", "assistant", Some("turn-2")),
            said("old", "user", Some("turn-3")),
        ];
        let started = [("turn-1", "m1"), ("turn-2", "m2")];
        let started = started.map(|(turn, id)| (turn.to_string(), id.to_string()));
        let removed = ["turn-2", "turn-3"].map(ToString::to_string);
        let found = messages_of(&messages, &removed, &started);
        assert_eq!(found, ["m2", "steer2", "a2", "old"]);
    }

    #[tokio::test]
    async fn a_thread_goes_back_with_its_files() {
        let f = repo();
        turn(&f, "save-file 1").await;
        let said = messages(&f);
        turn(&f, "save-file 2").await;
        assert_eq!(revert(&f, 1, "thread").await, None);
        assert_eq!(made(&f).unwrap(), "save-file 1");
        assert_eq!(messages(&f), said);
        assert_eq!(revert(&f, 0, "thread").await, None);
        assert_eq!((made(&f), messages(&f)), (None, 0));
        let names = std::process::Command::new("git")
            .current_dir(f.root.join("ws"))
            .args(["for-each-ref", "--format=%(refname)"])
            .output()
            .unwrap();
        let names = String::from_utf8(names.stdout).unwrap();
        assert_eq!(names.trim(), git::turn_ref(THREAD, 0));
    }

    #[tokio::test]
    async fn a_revert_that_cannot_restore_files_drops_nothing() {
        let f = fixture();
        turn(&f, "hello").await;
        let said = messages(&f);
        let detail = revert(&f, 0, "thread").await.unwrap();
        assert!(detail.starts_with("No git workspace"), "{detail}");
        assert!(revert(&f, 5, "thread").await.unwrap().contains("exceeds"));
        git_in(&f, &["init", "-q"]);
        let detail = revert(&f, 0, "thread").await.unwrap();
        assert!(detail.contains("unavailable for turn 0"), "{detail}");

        // Another thread at work in the same checkout.
        turn(&f, "save-file").await;
        let busy = f.root.join("ws");
        f.state.turn_checkouts.hold_folder(&busy, "someone else");
        let detail = revert(&f, 2, "files").await.unwrap();
        assert!(detail.starts_with("Another thread"), "{detail}");
        assert!(made(&f).is_some() && messages(&f) > said);
    }
}
