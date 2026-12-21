//! Thread write tools served from TypeScript's `Layers/AgentGateway.ts`: interrupt a thread,
//! rename it, link its pull request, archive it and set its goal.

use std::sync::Arc;

use serde_json::{json, Value};

use super::automation_tools::{assert_caller_may_drive_thread, db_read, require_thread_shell};
use super::tool_input::read_string;
use super::{load_tools, GatewayCaller, GatewayTool, ToolFailure, ToolGroup};
use crate::AppState;

type ToolResult = Result<Value, ToolFailure>;

/// TypeScript `THREAD_GOAL_MAX_CHARS` (`PROVIDER_SEND_TURN_MAX_INPUT_CHARS`).
const THREAD_GOAL_MAX_CHARS: usize = 500_000;

pub(super) fn tools() -> Vec<GatewayTool> {
    load_tools(
        include_str!("thread_write_tools.json"),
        ToolGroup::ThreadWrite,
    )
}

pub(super) async fn call(
    state: &Arc<AppState>,
    caller: &GatewayCaller,
    name: &str,
    args: &Value,
) -> ToolResult {
    match name {
        "saint_interrupt_thread" => interrupt_thread(state, caller, args).await,
        "saint_set_thread_title" => set_thread_title(state, caller, args).await,
        "saint_set_thread_pull_request" => set_thread_pull_request(state, caller, args).await,
        "saint_set_thread_archived" => set_thread_archived(state, caller, args).await,
        "saint_set_thread_goal" => set_thread_goal(state, caller, args).await,
        other => Err(format!("Unknown Saint tool \"{other}\".").into()),
    }
}

/// The caller and the target it may drive.
fn drivable_target(
    state: &AppState,
    caller: &GatewayCaller,
    thread_id: &str,
) -> Result<Value, ToolFailure> {
    let caller_shell = require_thread_shell(state, &caller.thread_id)?;
    let target = require_thread_shell(state, thread_id)?;
    assert_caller_may_drive_thread(state, &caller_shell, &target)?;
    Ok(target)
}

async fn dispatch(state: &Arc<AppState>, command: Value) -> Result<Value, ToolFailure> {
    crate::rpc::orchestration::dispatch_command(state.clone(), command)
        .await
        .map_err(|e| ToolFailure::Text(e.message))
}

fn command_id(kind: &str) -> String {
    format!("agent:{}:{kind}", uuid::Uuid::new_v4())
}

async fn interrupt_thread(
    state: &Arc<AppState>,
    caller: &GatewayCaller,
    args: &Value,
) -> ToolResult {
    let thread_id = read_string(args, "threadId", true)?.unwrap_or_default();
    // Stopping a higher-privileged thread's work is still driving it.
    let target = drivable_target(state, caller, &thread_id)?;
    let target_id = target["id"].as_str().unwrap_or_default().to_string();
    let active_turn_id = target["session"]["activeTurnId"].clone();
    let had_active_turn = !active_turn_id.is_null() || target["latestTurn"]["state"] == "running";
    let dispatched = dispatch(
        state,
        json!({
            "type": "thread.turn.interrupt",
            "commandId": command_id("interrupt"),
            "threadId": target_id,
            "createdAt": crate::rpc::features::now_iso(),
        }),
    )
    .await?;
    // The interrupt is only requested here: the provider settles the turn asynchronously.
    Ok(json!({
        "threadId": target_id,
        "interruptRequested": true,
        "hadActiveTurn": had_active_turn,
        "activeTurnId": if active_turn_id.is_string() { active_turn_id } else { Value::Null },
        "eventSequence": dispatched["sequence"],
    }))
}

async fn set_thread_title(
    state: &Arc<AppState>,
    caller: &GatewayCaller,
    args: &Value,
) -> ToolResult {
    let thread_id = read_string(args, "threadId", true)?.unwrap_or_default();
    let title = read_string(args, "title", true)?.unwrap_or_default();
    let target = drivable_target(state, caller, &thread_id)?;
    dispatch(
        state,
        json!({
            "type": "thread.meta.update",
            "commandId": command_id("rename"),
            "threadId": target["id"],
            "title": title,
        }),
    )
    .await?;
    Ok(json!({ "threadId": target["id"], "title": title }))
}

/// `isWorkspaceRootWithin`: `path` is `root` or inside it, compared lexically.
fn is_within(path: &str, root: &str) -> bool {
    let normalize = |p: &str| p.replace('\\', "/").trim_end_matches('/').to_string();
    let (path, root) = (normalize(path), normalize(root));
    path == root || path.starts_with(&format!("{root}/"))
}

/// TypeScript `resolveThreadWorkspaceCwd` (`checkpointing/Utils.ts`).
fn thread_workspace_cwd(thread: &Value, project: &Value) -> Option<String> {
    let text = |v: &Value| {
        v.as_str()
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
    };
    let worktree = text(&thread["worktreePath"]);
    let working = text(&thread["workingDirectory"]);
    let project_cwd = if project["kind"] == "chat" && worktree.is_none() {
        None
    } else {
        text(&project["workspaceRoot"])
    };
    let worktree_mode = worktree.is_some() || thread["envMode"] == "worktree";
    if worktree_mode {
        if let (Some(worktree), Some(working)) = (&worktree, &working) {
            let escapes = working
                .replace('\\', "/")
                .split('/')
                .any(|part| part == "..");
            if !escapes && is_within(working, worktree) {
                return Some(working.clone());
            }
        }
        return worktree;
    }
    working.or(project_cwd)
}

async fn set_thread_pull_request(
    state: &Arc<AppState>,
    caller: &GatewayCaller,
    args: &Value,
) -> ToolResult {
    let thread_id =
        read_string(args, "threadId", false)?.unwrap_or_else(|| caller.thread_id.clone());
    let reference = read_string(args, "reference", true)?.unwrap_or_default();
    let target = drivable_target(state, caller, &thread_id)?;
    let project_id = target["projectId"].as_str().unwrap_or_default().to_string();
    let scope = super::caller_scope();
    let project = db_read(state, |db| db.get_project_json(&project_id))?
        .filter(|p| scope.is_none() || p["ownerClientId"].as_str() == scope.as_deref())
        .ok_or_else(|| {
            ToolFailure::from(format!("Project for thread \"{thread_id}\" was not found."))
        })?;
    let cwd = thread_workspace_cwd(&target, &project).ok_or_else(|| {
        ToolFailure::from(format!(
            "Git workspace for thread \"{thread_id}\" is unavailable."
        ))
    })?;
    let pull_request = crate::rpc::projects_and_git::resolve_pull_request(
        state,
        &cwd,
        &reference,
        scope.as_deref(),
    )
    .await
    .map_err(|e| ToolFailure::Text(e.message))?;
    dispatch(
        state,
        json!({
            "type": "thread.meta.update",
            "commandId": command_id("pull-request"),
            "threadId": target["id"],
            "lastKnownPr": pull_request,
        }),
    )
    .await?;
    Ok(json!({ "threadId": target["id"], "pullRequest": pull_request }))
}

async fn set_thread_archived(
    state: &Arc<AppState>,
    caller: &GatewayCaller,
    args: &Value,
) -> ToolResult {
    let thread_id =
        read_string(args, "threadId", false)?.unwrap_or_else(|| caller.thread_id.clone());
    let archived = match args.get("archived") {
        None | Some(Value::Null) => {
            return Err("Missing required argument \"archived\".".into());
        }
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err("Argument \"archived\" must be a boolean.".into()),
    };
    let target = drivable_target(state, caller, &thread_id)?;
    dispatch(
        state,
        json!({
            "type": if archived { "thread.archive" } else { "thread.unarchive" },
            "commandId": command_id("archive"),
            "threadId": target["id"],
        }),
    )
    .await?;
    Ok(json!({ "threadId": target["id"], "archived": archived }))
}

/// TypeScript `readThreadGoalArg`.
fn read_goal(args: &Value) -> Result<String, ToolFailure> {
    match args.get("goal") {
        None => Err("Missing required argument \"goal\".".into()),
        Some(Value::Null) => Ok(String::new()),
        Some(Value::String(goal)) => {
            let goal = goal.trim();
            if goal.encode_utf16().count() > THREAD_GOAL_MAX_CHARS {
                return Err(format!(
                    "Argument \"goal\" must be at most {THREAD_GOAL_MAX_CHARS} characters."
                )
                .into());
            }
            Ok(goal.to_string())
        }
        Some(_) => Err("Argument \"goal\" must be a string or null.".into()),
    }
}

async fn set_thread_goal(
    state: &Arc<AppState>,
    caller: &GatewayCaller,
    args: &Value,
) -> ToolResult {
    let thread_id =
        read_string(args, "threadId", false)?.unwrap_or_else(|| caller.thread_id.clone());
    for flag in ["achieved", "blocked"] {
        if args.get(flag).is_some_and(|v| !v.is_boolean()) {
            return Err(format!("Argument \"{flag}\" must be a boolean.").into());
        }
    }
    let achieved = args["achieved"] == true;
    let blocked = args["blocked"] == true;
    if achieved && blocked {
        return Err("Arguments \"achieved\" and \"blocked\" are mutually exclusive.".into());
    }
    let goal = if achieved || blocked {
        String::new()
    } else {
        read_goal(args)?
    };
    let target = drivable_target(state, caller, &thread_id)?;
    let current_goal = target["goal"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_string();
    if (achieved || blocked) && current_goal.is_empty() {
        return Err(format!(
            "Thread has no active goal to mark {}.",
            if achieved { "achieved" } else { "blocked" }
        )
        .into());
    }
    let mut command = json!({
        "type": "thread.meta.update",
        "commandId": command_id("goal"),
        "threadId": target["id"],
    });
    if achieved {
        command["goalAchieved"] = json!(true);
    } else if blocked {
        command["goalPaused"] = json!(true);
    } else {
        command["goal"] = json!(goal);
    }
    dispatch(state, command).await?;
    Ok(if achieved {
        json!({ "threadId": target["id"], "goal": null, "achieved": true })
    } else if blocked {
        json!({ "threadId": target["id"], "goal": target["goal"], "blocked": true, "paused": true })
    } else {
        json!({ "threadId": target["id"], "goal": if goal.is_empty() { Value::Null } else { json!(goal) } })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_gateway::flow_tools::tests::{body_of, call_as, running, text_of};

    fn shell(state: &AppState, thread_id: &str) -> Value {
        state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .get_thread_shell_json(thread_id)
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn an_agent_renames_archives_interrupts_and_sets_goals() {
        let (state, tmp) = crate::rpc::features::tests::test_state();
        running(&state, "t-1", "t-1:turn");
        running(&state, "t-2", "t-2:turn");

        let renamed = body_of(
            &call_as(
                &state,
                "t-1",
                "saint_set_thread_title",
                json!({ "threadId": "t-2", "title": " New " }),
            )
            .await,
        );
        assert_eq!(renamed, json!({ "threadId": "t-2", "title": "New" }));
        assert_eq!(shell(&state, "t-2")["title"], "New");
        assert_eq!(
            text_of(
                &call_as(
                    &state,
                    "t-1",
                    "saint_set_thread_title",
                    json!({ "threadId": "nope", "title": "x" })
                )
                .await
            ),
            "Thread \"nope\" was not found."
        );

        let interrupted = body_of(
            &call_as(
                &state,
                "t-1",
                "saint_interrupt_thread",
                json!({ "threadId": "t-2" }),
            )
            .await,
        );
        assert_eq!(interrupted["interruptRequested"], true);
        assert_eq!(interrupted["hadActiveTurn"], true);
        assert!(
            interrupted["eventSequence"].as_i64().is_some(),
            "{interrupted}"
        );

        let set = body_of(
            &call_as(
                &state,
                "t-1",
                "saint_set_thread_goal",
                json!({ "goal": "  Ship it " }),
            )
            .await,
        );
        assert_eq!(set, json!({ "threadId": "t-1", "goal": "Ship it" }));
        assert_eq!(shell(&state, "t-1")["goal"], "Ship it");
        assert_eq!(
            text_of(
                &call_as(
                    &state,
                    "t-1",
                    "saint_set_thread_goal",
                    json!({ "achieved": true, "blocked": true })
                )
                .await
            ),
            "Arguments \"achieved\" and \"blocked\" are mutually exclusive."
        );
        assert_eq!(
            text_of(
                &call_as(
                    &state,
                    "t-1",
                    "saint_set_thread_goal",
                    json!({ "achieved": "yes" })
                )
                .await
            ),
            "Argument \"achieved\" must be a boolean."
        );
        assert_eq!(
            text_of(&call_as(&state, "t-1", "saint_set_thread_goal", json!({})).await),
            "Missing required argument \"goal\"."
        );
        let done = body_of(
            &call_as(
                &state,
                "t-1",
                "saint_set_thread_goal",
                json!({ "achieved": true }),
            )
            .await,
        );
        assert_eq!(
            done,
            json!({ "threadId": "t-1", "goal": null, "achieved": true })
        );
        assert_eq!(
            text_of(
                &call_as(
                    &state,
                    "t-1",
                    "saint_set_thread_goal",
                    json!({ "blocked": true })
                )
                .await
            ),
            "Thread has no active goal to mark blocked."
        );

        assert_eq!(
            text_of(
                &call_as(
                    &state,
                    "t-1",
                    "saint_set_thread_archived",
                    json!({ "threadId": "t-2" })
                )
                .await
            ),
            "Missing required argument \"archived\"."
        );
        let archived = body_of(
            &call_as(
                &state,
                "t-1",
                "saint_set_thread_archived",
                json!({ "threadId": "t-2", "archived": true }),
            )
            .await,
        );
        assert_eq!(archived, json!({ "threadId": "t-2", "archived": true }));
        assert!(shell(&state, "t-2")["archivedAt"].is_string());

        // Without a project the pull request has nowhere to be looked up.
        assert_eq!(
            text_of(
                &call_as(
                    &state,
                    "t-1",
                    "saint_set_thread_pull_request",
                    json!({ "reference": "#1" })
                )
                .await
            ),
            "Project for thread \"t-1\" was not found."
        );
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn the_workspace_cwd_follows_typescript() {
        let project = json!({ "kind": "project", "workspaceRoot": "/repo" });
        assert_eq!(
            thread_workspace_cwd(&json!({}), &project).as_deref(),
            Some("/repo")
        );
        assert_eq!(
            thread_workspace_cwd(
                &json!({ "worktreePath": "/wt", "workingDirectory": "/wt/pkg" }),
                &project
            )
            .as_deref(),
            Some("/wt/pkg")
        );
        assert_eq!(
            thread_workspace_cwd(
                &json!({ "worktreePath": "/wt", "workingDirectory": "/other" }),
                &project
            )
            .as_deref(),
            Some("/wt")
        );
        assert_eq!(
            thread_workspace_cwd(
                &json!({}),
                &json!({ "kind": "chat", "workspaceRoot": "/c" })
            ),
            None
        );
        assert_eq!(
            thread_workspace_cwd(&json!({ "workingDirectory": "/repo/sub" }), &project).as_deref(),
            Some("/repo/sub")
        );
    }
}
