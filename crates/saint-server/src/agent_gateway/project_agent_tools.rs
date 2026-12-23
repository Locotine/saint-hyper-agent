//! The hub project agent tools (TypeScript `agentGateway/projectAgentTools.ts`): what a hub's
//! coordinator, its workers and the hub's other threads read and write through the
//! `ProjectAgentService` methods, each checked against the caller's principal.

use std::sync::Arc;

use serde_json::{json, Value};

use super::automation_tools::db_read;
use super::hub_work::{self, principal_for, Principal};
use super::project_agent_input::{self as input, decode, Field};
use super::{load_tools, GatewayCaller, GatewayTool, ToolGroup};
use crate::project_agent;
use crate::project_agent_documents::{self as documents, Actor, ActorKind};
use crate::rpc_ws::RpcError;
use crate::AppState;

type ToolResult = Result<Value, super::ToolFailure>;

pub(super) fn tools() -> Vec<GatewayTool> {
    load_tools(
        include_str!("project_agent_tools.json"),
        ToolGroup::ProjectAgent,
    )
}

pub(super) async fn call(
    state: &Arc<AppState>,
    caller: &GatewayCaller,
    name: &str,
    args: &Value,
) -> ToolResult {
    let principal = principal_for(state, &caller.thread_id)?;
    match name {
        "saint_project_get_overview" => get_overview(state, caller, &principal, args),
        "saint_project_list_tasks" => list_tasks(state, caller, &principal, args),
        "saint_project_read_document" => read_document(state, caller, &principal, args),
        "saint_project_write_document" => write_document(state, caller, &principal, args),
        "saint_project_report_result" => report_result(state, caller, &principal, args),
        "saint_project_context" => {
            let input = decode(input::GET_OVERVIEW, args)?;
            service(documents::build_context_packet(
                state,
                &actor(caller, &principal),
                text(&input, "projectId"),
            ))
        }
        "saint_project_remember" => remember(state, caller, &principal, args),
        "saint_project_forget" => forget(state, caller, &principal, args),
        "saint_project_link_repository" => link_repository(state, caller, &principal, args),
        "saint_project_library_add" => {
            let input = decode_with_request_id(input::LIBRARY_ADD, args)?;
            service(
                project_agent::library_add(
                    state,
                    &actor(caller, &principal),
                    text(&input, "requestId"),
                    text(&input, "projectId"),
                    text(&input, "sourcePath"),
                    input["destinationPath"].as_str(),
                )
                .await,
            )
        }
        "saint_project_list_threads" => list_threads(state, &principal, args),
        "saint_project_library_list" => {
            let input = decode(input::LIBRARY_LIST, args)?;
            let project_id = text(&input, "projectId");
            require_project_access(state, caller, &principal, project_id)?;
            service(
                project_agent::library_list(state, project_id, input["relativePath"].as_str())
                    .await,
            )
        }
        other => Err(format!("Unknown Saint tool \"{other}\".").into()),
    }
}

fn service<T>(result: Result<T, RpcError>) -> Result<T, super::ToolFailure> {
    result.map_err(|error| error.message.into())
}

/// The decoded input of a tool whose `requestId` TypeScript defaults to a fresh UUID.
fn decode_with_request_id(fields: &[Field], args: &Value) -> Result<Value, super::ToolFailure> {
    let mut args = args.clone();
    if let Some(map) = args.as_object_mut() {
        if map.get("requestId").map_or(true, Value::is_null) {
            map.insert(
                "requestId".into(),
                Value::String(uuid::Uuid::new_v4().to_string()),
            );
        }
    }
    Ok(decode(fields, &args)?)
}

/// The caller as the documents service sees it.
fn actor<'a>(caller: &'a GatewayCaller, principal: &'a Principal) -> Actor<'a> {
    Actor {
        kind: match principal {
            Principal::Coordinator(_) => ActorKind::Coordinator,
            Principal::Worker(_) => ActorKind::Worker,
            Principal::GroupMember(_) => ActorKind::GroupMember,
            Principal::Unmanaged(_) => ActorKind::Unmanaged,
        },
        thread_id: Some(&caller.thread_id),
        project_id: Some(principal.project_id()),
    }
}

/// TypeScript `requireProjectAccess` for an agent principal.
fn require_project_access(
    state: &AppState,
    caller: &GatewayCaller,
    principal: &Principal,
    project_id: &str,
) -> Result<(), super::ToolFailure> {
    service(documents::require_project_access(
        state,
        &actor(caller, principal),
        project_id,
    ))
}

fn text<'a>(input: &'a Value, key: &str) -> &'a str {
    input[key].as_str().unwrap_or_default()
}

fn read_document(
    state: &AppState,
    caller: &GatewayCaller,
    principal: &Principal,
    args: &Value,
) -> ToolResult {
    let input = decode(input::READ_DOCUMENT, args)?;
    service(documents::read_document(
        state,
        &actor(caller, principal),
        text(&input, "projectId"),
        text(&input, "logicalPath"),
        input["revision"].as_i64(),
    ))
}

fn write_document(
    state: &AppState,
    caller: &GatewayCaller,
    principal: &Principal,
    args: &Value,
) -> ToolResult {
    let input = decode(input::WRITE_DOCUMENT, args)?;
    service(documents::write_document(
        state,
        &actor(caller, principal),
        &documents::WriteDocument {
            request_id: text(&input, "requestId"),
            project_id: text(&input, "projectId"),
            logical_path: text(&input, "logicalPath"),
            expected_revision: input["expectedRevision"].as_i64(),
            content: text(&input, "content"),
            sources: &input["sources"],
            import_external: input["importExternal"] == true,
        },
    ))
}

fn report_result(
    state: &AppState,
    caller: &GatewayCaller,
    principal: &Principal,
    args: &Value,
) -> ToolResult {
    let input = decode(input::REPORT_RESULT, args)?;
    service(documents::report_result(
        state,
        &actor(caller, principal),
        &documents::ReportResult {
            project_id: text(&input, "projectId"),
            task_id: text(&input, "taskId"),
            attempt_id: input["attemptId"].as_str(),
            summary: text(&input, "summary"),
            evidence_kind: text(&input, "evidenceKind"),
        },
    ))
}

fn remember(
    state: &AppState,
    caller: &GatewayCaller,
    principal: &Principal,
    args: &Value,
) -> ToolResult {
    let input = decode_with_request_id(input::REMEMBER, args)?;
    service(documents::remember(
        state,
        &actor(caller, principal),
        &documents::Remember {
            request_id: text(&input, "requestId"),
            project_id: text(&input, "projectId"),
            note: text(&input, "note"),
            title: input["title"].as_str(),
        },
    ))
}

fn forget(
    state: &AppState,
    caller: &GatewayCaller,
    principal: &Principal,
    args: &Value,
) -> ToolResult {
    let input = decode_with_request_id(input::FORGET, args)?;
    service(documents::forget(
        state,
        &actor(caller, principal),
        text(&input, "requestId"),
        text(&input, "projectId"),
        text(&input, "path"),
    ))
}

fn get_overview(
    state: &AppState,
    caller: &GatewayCaller,
    principal: &Principal,
    args: &Value,
) -> ToolResult {
    let input = decode(input::GET_OVERVIEW, args)?;
    let project_id = text(&input, "projectId");
    require_project_access(state, caller, principal, project_id)?;
    let mut overview = service(project_agent::build_overview(state, project_id))?;
    // Library hosting fields (the remote URL may carry credentials) are only surfaced to the
    // user; agent principals get the config without them.
    if let Some(config) = overview["config"].as_object_mut() {
        for key in ["libraryPath", "libraryRemoteUrl", "libraryPushOnChange"] {
            config.remove(key);
        }
    }
    Ok(overview)
}

fn list_tasks(
    state: &AppState,
    caller: &GatewayCaller,
    principal: &Principal,
    args: &Value,
) -> ToolResult {
    let input = decode(input::LIST_TASKS, args)?;
    let project_id = text(&input, "projectId");
    require_project_access(state, caller, principal, project_id)?;
    let (tasks, next_cursor) = db_read(state, |db| {
        db.list_project_agent_tasks(
            project_id,
            input["goalId"].as_str(),
            input["cursor"].as_str(),
            input["limit"].as_u64().unwrap_or(50) as usize,
            input["includeArchived"] == true,
        )
    })?;
    Ok(json!({ "tasks": tasks, "nextCursor": next_cursor }))
}

/// TypeScript `linkRepository`: the hub's coordinator links an ordinary repository, named by
/// project id or by its workspace path.
fn link_repository(
    state: &AppState,
    caller: &GatewayCaller,
    principal: &Principal,
    args: &Value,
) -> ToolResult {
    let input = decode_with_request_id(input::LINK_REPOSITORY, args)?;
    let linked_project_id = input["linkedProjectId"].as_str();
    let workspace_path = input["workspacePath"].as_str();
    if linked_project_id.is_none() == workspace_path.is_none() {
        return Err("Pass exactly one of linkedProjectId or workspacePath.".into());
    }
    let project_id = input["projectId"].as_str().unwrap_or_default();
    if !matches!(principal, Principal::Coordinator(hub) if hub == project_id) {
        return Err("Only the hub's coordinator can link a repository.".into());
    }
    let linked_project_id = match (linked_project_id, workspace_path) {
        (Some(id), _) => id.to_string(),
        (None, Some(path)) => {
            // Node `path.resolve`: relative to the server's working directory, `.`/`..` folded.
            let absolute = std::env::current_dir().unwrap_or_default().join(path);
            let root = crate::project_agent_library::lexical_normalize(&absolute);
            db_read(state, |db| {
                db.find_project_by_workspace_root(&root.to_string_lossy())
            })?
            .ok_or_else(|| format!("No Saint project owns workspace \"{path}\"."))?
        }
        (None, None) => unreachable!("exactly one link target was checked above"),
    };
    service(project_agent::link_project_into_group(
        state,
        input["requestId"].as_str().unwrap_or_default(),
        project_id,
        &linked_project_id,
        "coordinator",
        Some(&caller.thread_id),
    ))
}

// ---------------------------------------------------------------------------------------------
// Hub threads (TypeScript `listGroupThreads`, `@saint/shared/groupThreadState`)
// ---------------------------------------------------------------------------------------------

/// TypeScript `isLatestTurnSettled`.
fn latest_turn_settled(turn: &Value, session: &Value) -> bool {
    let present = |key: &str| turn[key].as_str().is_some_and(|v| !v.is_empty());
    if !present("startedAt") || !present("completedAt") {
        return false;
    }
    if matches!(turn["state"].as_str(), Some("interrupted" | "error")) || session.is_null() {
        return true;
    }
    hub_work::session_status(session) != "running"
}

/// TypeScript `resolveGroupThreadState` for a server thread shell.
fn group_thread_state(
    shell: &Value,
    task: Option<&Value>,
    index_archived: bool,
    needs_you: bool,
) -> &'static str {
    if !shell["archivedAt"].is_null()
        || index_archived
        || task.is_some_and(|task| {
            !task["archivedAt"].is_null()
                || matches!(task["status"].as_str(), Some("done" | "cancelled"))
        })
    {
        return "resolved";
    }
    let session = &shell["session"];
    let pending = hub_work::can_answer_pending(session)
        && (shell["hasPendingApprovals"] == true || shell["hasPendingUserInput"] == true);
    let errored = (!session.is_null() && hub_work::session_status(session) == "error")
        || (shell["latestTurn"]["state"] == "error"
            && latest_turn_settled(&shell["latestTurn"], session));
    if pending || needs_you || errored {
        return "waiting";
    }
    if hub_work::actively_working(shell)
        || (!session.is_null()
            && matches!(hub_work::session_status(session), "connecting" | "starting"))
    {
        return "working";
    }
    let pr = &shell["lastKnownPr"];
    if pr.is_object() {
        if pr["state"] == "open" {
            if pr["isDraft"] != true {
                return "review";
            }
        } else {
            return "resolved";
        }
    }
    "idle"
}

/// TypeScript `GROUP_THREAD_STATE_LABELS`.
fn group_thread_state_label(state: &str) -> &'static str {
    match state {
        "waiting" => "Waiting on you",
        "working" => "Working",
        "review" => "Ready for review",
        "landing" => "Landing",
        "idle" => "Idle",
        _ => "Resolved",
    }
}

/// TypeScript `listGroupThreads`: every hub thread, in the hub and in linked repositories, with
/// its live state, most urgent first.
fn list_threads(state: &AppState, principal: &Principal, args: &Value) -> ToolResult {
    let input = decode(input::LIST_THREADS, args)?;
    let project_id = text(&input, "projectId");
    if !matches!(principal, Principal::Coordinator(hub) if hub == project_id) {
        return Err("Only the hub's coordinator can list hub threads.".into());
    }
    service(project_agent::require_group_coordinator_project(
        state, project_id,
    ))?;
    let config = db_read(state, |db| db.get_project_agent_config_row(project_id))?
        .ok_or_else(|| "Project Coordinator is not configured.".to_string())?;
    let coordinator = config.to_contract_json()["coordinatorThreadId"]
        .as_str()
        .map(ToString::to_string);
    let members = db_read(state, |db| {
        db.list_project_agent_group_threads(project_id, coordinator.as_deref())
    })?;
    let index = db_read(state, |db| db.list_project_agent_thread_index(project_id))?;
    let workers = db_read(state, |db| {
        db.list_project_agent_managed_workers(project_id)
    })?;
    let mut rows = Vec::new();
    for member in members {
        let Some(shell) = db_read(state, |db| db.get_thread_shell_json(&member.thread_id))? else {
            continue;
        };
        let task = match db_read(state, |db| {
            db.project_agent_task_for_thread(&member.thread_id)
        })? {
            Some((task_id, task_project)) if task_project == project_id => {
                db_read(state, |db| db.get_project_agent_task(project_id, &task_id))?
            }
            _ => None,
        };
        let index_archived = index.iter().any(|entry| {
            entry["threadId"] == member.thread_id.as_str() && entry["archived"] == true
        });
        let needs_you = workers
            .iter()
            .any(|w| w["threadId"] == member.thread_id.as_str() && w["needsYou"] == true);
        let thread_state = group_thread_state(&shell, task.as_ref(), index_archived, needs_you);
        let thread_project = shell["projectId"].as_str().unwrap_or_default();
        let project_title = db_read(state, |db| db.get_project_json(thread_project))?
            .map(|project| project["title"].clone())
            .unwrap_or(Value::Null);
        let pr = &shell["lastKnownPr"];
        let mut row = json!({
            "threadId": shell["id"],
            "title": shell["title"],
            "projectId": thread_project,
            "projectTitle": project_title,
            "state": thread_state,
            "stateLabel": group_thread_state_label(thread_state),
            "taskId": task.as_ref().map_or(Value::Null, |task| task["id"].clone()),
            "pullRequestUrl": if pr.is_object() { pr["url"].clone() } else { Value::Null },
            "pullRequestState": if pr.is_object() { pr["state"].clone() } else { Value::Null },
            "updatedAt": shell["updatedAt"],
        });
        if pr.is_object() && !pr["isDraft"].is_null() {
            row["pullRequestIsDraft"] = pr["isDraft"].clone();
        }
        rows.push(row);
    }
    let rank = |state: &Value| match state.as_str() {
        Some("waiting") => 0,
        Some("working") => 1,
        Some("review") => 2,
        Some("landing") => 3,
        Some("idle") => 4,
        Some("resolved") => 5,
        _ => 9,
    };
    rows.sort_by(|left, right| {
        rank(&left["state"])
            .cmp(&rank(&right["state"]))
            .then_with(|| {
                right["updatedAt"]
                    .as_str()
                    .unwrap_or_default()
                    .cmp(left["updatedAt"].as_str().unwrap_or_default())
            })
    });
    Ok(json!({ "threads": rows }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_gateway::flow_tools::tests::{body_of, call_as, running, text_of};
    use crate::agent_gateway::hub_work::tests::hub_with_item;

    fn thread_in(state: &AppState, thread_id: &str, project_id: &str) {
        let db = state.db.as_ref().unwrap().lock().unwrap();
        let now = crate::rpc::features::now_iso();
        db.upsert_thread(
            thread_id,
            project_id,
            thread_id,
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

    /// The folder of `repo`; absolute paths have a drive on Windows.
    fn repo_root() -> String {
        let folder = std::env::temp_dir().join("saint-repo");
        folder.to_string_lossy().into_owned()
    }

    /// The Hub of `hub_with_item`, with an active goal, a managed `worker` on a running task, a
    /// `member` thread living in the Hub, an `outsider` and an ordinary repository `repo`.
    fn hub_with_principals(state: &Arc<AppState>) -> String {
        hub_with_item(state);
        thread_in(state, "worker", "hub");
        thread_in(state, "member", "hub");
        let task_id = {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            let now = crate::rpc::features::now_iso();
            db.upsert_project(
                "repo",
                "project",
                "Repo",
                &repo_root(),
                None,
                "[]",
                false,
                None,
                &now,
                &now,
            )
            .unwrap();
            db.create_project_agent_goal("hub", "Ship it", None, "{}")
                .unwrap()
                .unwrap();
            db.record_managed_workers(&saint_sqlite::repo_hub_work::ManagedWorkerBatch {
                project_id: "hub",
                coordinator_thread_id: "coord",
                request_id: "r",
                batch_id: "b",
                threads: &[("worker".into(), "Docs".into(), None)],
                now: &now,
            })
            .unwrap()
            .unwrap();
            db.project_agent_task_for_thread("worker")
                .unwrap()
                .unwrap()
                .0
        };
        for thread in ["coord", "worker", "member", "outsider"] {
            running(state, thread, &format!("{thread}:turn"));
        }
        task_id
    }

    #[tokio::test]
    async fn principals_read_and_write_hub_documents_like_typescript() {
        let (state, tmp) = crate::rpc::features::tests::test_state();
        hub_with_principals(&state);
        let call = |thread: &'static str, name: &'static str, args: Value| {
            let state = state.clone();
            async move { call_as(&state, thread, name, args).await }
        };
        assert_eq!(
            text_of(&call("coord", "saint_project_get_overview", json!({})).await),
            "Invalid tool input: Missing key\n  at [\"projectId\"]"
        );
        assert_eq!(
            text_of(
                &call(
                    "outsider",
                    "saint_project_get_overview",
                    json!({"projectId": "hub"})
                )
                .await
            ),
            "This thread cannot access another project's coordinator."
        );
        let overview = body_of(
            &call(
                "member",
                "saint_project_get_overview",
                json!({"projectId": "hub"}),
            )
            .await,
        );
        assert_eq!(overview["projectId"], "hub");
        assert!(overview["config"].get("libraryPushOnChange").is_none());
        let packet = body_of(
            &call(
                "worker",
                "saint_project_context",
                json!({"projectId": "hub"}),
            )
            .await,
        );
        assert_eq!(packet["goal"]["objective"], "Ship it");
        assert_eq!(packet["documentReferences"][3], "docs/project-bot.md");
        assert_eq!(packet["historicalCoverage"], "none");
        assert!(packet["characterCount"].as_u64().unwrap() > 1000);
        assert_eq!(packet["tasks"].as_array().unwrap().len(), 1);
        let tasks = body_of(
            &call(
                "coord",
                "saint_project_list_tasks",
                json!({"projectId": "hub"}),
            )
            .await,
        );
        assert_eq!(tasks["tasks"].as_array().unwrap().len(), 1);

        let write = |thread: &'static str, path: &'static str, extra: Value| {
            let mut args = json!({
                "requestId": format!("{thread}-{path}-{extra}"),
                "projectId": "hub",
                "logicalPath": path,
                "content": format!("# {path}\n"),
            });
            for (key, value) in extra.as_object().unwrap() {
                args[key] = value.clone();
            }
            call(thread, "saint_project_write_document", args)
        };
        let saved = body_of(&write("coord", "docs/plan.md", json!({})).await);
        assert_eq!(saved["revision"], 1);
        assert_eq!(saved["authorKind"], "coordinator");
        assert_eq!(saved["authorThreadId"], "coord");
        for (thread, path, error) in [
            (
                "worker",
                "docs/x.md",
                "Only the user or the coordinator can rewrite curated project knowledge.",
            ),
            (
                "worker",
                "inbox/other/a.md",
                "Workers can only write their own inbox entries.",
            ),
            (
                "member",
                "notes.md",
                "Only the user can edit project instructions and notes.",
            ),
            (
                "member",
                "plans.md",
                "This thread has no write access to project documents.",
            ),
            (
                "worker",
                "overview.md",
                "Generated views cannot be overwritten directly.",
            ),
            (
                "worker",
                "memory/threads/member.md",
                "This principal cannot write that memory document.",
            ),
            (
                "coord",
                "memory/MEMORY.md",
                "Coordinator memory writes require the latest revision.",
            ),
            ("coord", "../x.md", "Document path rejects segment \"..\"."),
        ] {
            assert_eq!(
                text_of(&write(thread, path, json!({})).await),
                error,
                "{thread} {path}"
            );
        }
        body_of(&write("worker", "inbox/worker/a.md", json!({})).await);
        body_of(&write("member", "memory/threads/member.md", json!({})).await);
        assert_eq!(
            text_of(&write("coord", "docs/plan.md", json!({"expectedRevision": 5})).await),
            "Document changed. Reload and retry with the latest revision."
        );

        // A Markdown file edited outside Saint is never overwritten unless imported.
        let mirror = state
            .config
            .state_dir
            .join("project-context/hub/docs/plan.md");
        assert_eq!(
            std::fs::read_to_string(&mirror).unwrap(),
            "# docs/plan.md\n"
        );
        std::fs::write(&mirror, "edited outside\n").unwrap();
        let read = body_of(
            &call(
                "worker",
                "saint_project_read_document",
                json!({"projectId": "hub", "logicalPath": "docs/plan.md"}),
            )
            .await,
        );
        assert_eq!(read["head"]["conflictPending"], true);
        assert_eq!(read["document"]["content"], "# docs/plan.md\n");
        assert_eq!(read["history"].as_array().unwrap().len(), 1);
        assert_eq!(
            text_of(&write("coord", "docs/plan.md", json!({"expectedRevision": 1})).await),
            "The Markdown file changed outside Saint. Import the external copy explicitly instead of overwriting it."
        );
        let imported = body_of(
            &write(
                "coord",
                "docs/plan.md",
                json!({"expectedRevision": 1, "importExternal": true}),
            )
            .await,
        );
        assert_eq!(imported["content"], "edited outside\n");
        assert_eq!(
            text_of(
                &call(
                    "worker",
                    "saint_project_read_document",
                    json!({"projectId": "hub", "logicalPath": "missing.md"}),
                )
                .await
            ),
            "Document was not found."
        );
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn hub_threads_remember_report_and_link_like_typescript() {
        let (state, tmp) = crate::rpc::features::tests::test_state();
        let task_id = hub_with_principals(&state);
        let call = |thread: &'static str, name: &'static str, args: Value| {
            let state = state.clone();
            async move { call_as(&state, thread, name, args).await }
        };
        let memory_index = || {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            db.read_project_agent_document("hub", "memory/MEMORY.md", None)
                .unwrap()
                .map(|read| read["document"]["content"].as_str().unwrap().to_string())
                .unwrap_or_default()
        };
        let today: String = crate::rpc::features::now_iso().chars().take(10).collect();
        let note = "Releases go out on Tuesdays after the review call";
        let saved = body_of(
            &call(
                "worker",
                "saint_project_remember",
                json!({"projectId": "hub", "note": note}),
            )
            .await,
        );
        let path = format!("memory/{today}-releases-go-out-on-tuesdays-after-the-review-cal.md");
        assert_eq!(
            saved,
            json!({"path": path, "updated": true, "deduplicated": false})
        );
        assert!(memory_index().contains(&format!(
            "- [Releases go out on Tuesdays after the review call]({path}) — {note}"
        )));
        let again = body_of(
            &call(
                "member",
                "saint_project_remember",
                json!({"projectId": "hub", "note": format!("{note}, always.")}),
            )
            .await,
        );
        assert_eq!(
            again,
            json!({"path": path, "updated": true, "deduplicated": true})
        );
        assert_eq!(
            text_of(
                &call(
                    "outsider",
                    "saint_project_remember",
                    json!({"projectId": "repo", "note": "x"})
                )
                .await
            ),
            "This thread cannot access another project's coordinator."
        );
        assert_eq!(
            text_of(
                &call(
                    "coord",
                    "saint_project_forget",
                    json!({"projectId": "hub", "path": "memory/MEMORY.md"})
                )
                .await
            ),
            "Only hub memory notes (memory/<date>-<slug>.md) can be forgotten."
        );
        let forgot = body_of(
            &call(
                "coord",
                "saint_project_forget",
                json!({"projectId": "hub", "path": path}),
            )
            .await,
        );
        assert_eq!(forgot, json!({"deleted": true}));
        assert!(!memory_index().contains(&path));

        // Workers report only their own task, which moves to review.
        assert_eq!(
            text_of(
                &call(
                    "member",
                    "saint_project_report_result",
                    json!({"requestId": "r1", "projectId": "hub", "taskId": task_id, "summary": "done"}),
                )
                .await
            ),
            "Unknown principal."
        );
        let activity = body_of(
            &call(
                "worker",
                "saint_project_report_result",
                json!({"requestId": "r2", "projectId": "hub", "taskId": task_id, "summary": " Wrote the docs "}),
            )
            .await,
        );
        assert_eq!(
            activity["summary"],
            "Worker outcome recorded; task remains under review until accepted. Wrote the docs"
        );
        let task = {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            db.get_project_agent_task("hub", &task_id).unwrap().unwrap()
        };
        assert_eq!(task["status"], "review");

        // Only the coordinator lists the hub's threads, with their task and live state.
        assert_eq!(
            text_of(
                &call(
                    "worker",
                    "saint_project_list_threads",
                    json!({"projectId": "hub"})
                )
                .await
            ),
            "Only the hub's coordinator can list hub threads."
        );
        let threads = body_of(
            &call(
                "coord",
                "saint_project_list_threads",
                json!({"projectId": "hub"}),
            )
            .await,
        );
        let rows = threads["threads"].as_array().unwrap();
        let worker = rows.iter().find(|row| row["threadId"] == "worker").unwrap();
        assert_eq!(worker["taskId"], task_id.as_str());
        assert_eq!(worker["projectTitle"], "Hub");
        assert!(worker.get("pullRequestIsDraft").is_none());
        assert!(rows.iter().any(|row| row["threadId"] == "member"));
        assert!(rows.iter().all(|row| row["threadId"] != "coord"));

        // Only the coordinator links, by project id or workspace path.
        assert_eq!(
            text_of(
                &call(
                    "worker",
                    "saint_project_link_repository",
                    json!({"projectId": "hub", "linkedProjectId": "repo"})
                )
                .await
            ),
            "Only the hub's coordinator can link a repository."
        );
        assert_eq!(
            text_of(
                &call(
                    "coord",
                    "saint_project_link_repository",
                    json!({"projectId": "hub"})
                )
                .await
            ),
            "Pass exactly one of linkedProjectId or workspacePath."
        );
        assert_eq!(
            text_of(
                &call(
                    "coord",
                    "saint_project_link_repository",
                    json!({"projectId": "hub", "workspacePath": "/tmp/nope"})
                )
                .await
            ),
            "No Saint project owns workspace \"/tmp/nope\"."
        );
        let linked = body_of(
            &call(
                "coord",
                "saint_project_link_repository",
                json!({"projectId": "hub", "workspacePath": format!("{}/./saint-repo/", std::env::temp_dir().display())}),
            )
            .await,
        );
        assert_eq!(linked["linkedProjectIds"], json!(["repo"]));
        assert_eq!(
            text_of(
                &call(
                    "coord",
                    "saint_project_link_repository",
                    json!({"projectId": "hub", "linkedProjectId": "hub"})
                )
                .await
            ),
            "A hub cannot link to itself."
        );
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn hub_threads_add_workspace_files_to_the_library() {
        let (state, tmp) = crate::rpc::features::tests::test_state();
        hub_with_principals(&state);
        let workspace = tmp.join("hub-workspace");
        std::fs::create_dir_all(workspace.join("notes/node_modules")).unwrap();
        std::fs::create_dir_all(workspace.join("notes/.git")).unwrap();
        std::fs::write(workspace.join("notes/a.md"), "# A\n").unwrap();
        std::fs::write(workspace.join("notes/node_modules/x.js"), "x").unwrap();
        std::fs::write(workspace.join("notes/.git/HEAD"), "x").unwrap();
        {
            let db = state.db.as_ref().unwrap().lock().unwrap();
            let now = crate::rpc::features::now_iso();
            db.upsert_project(
                "hub",
                "group",
                "Hub",
                &workspace.to_string_lossy(),
                None,
                "[]",
                false,
                None,
                &now,
                &now,
            )
            .unwrap();
        }
        let add = |source: &'static str| {
            let state = state.clone();
            async move {
                call_as(
                    &state,
                    "member",
                    "saint_project_library_add",
                    json!({"projectId": "hub", "sourcePath": source}),
                )
                .await
            }
        };
        assert_eq!(
            text_of(&add(".").await),
            "Choose a file or folder inside the workspace, not the workspace root."
        );
        assert_eq!(
            text_of(&add("../").await),
            "Library source \"../\" must stay inside the calling thread's workspace."
        );
        assert_eq!(
            text_of(&add("missing").await),
            "Library source \"missing\" was not found in the workspace."
        );
        assert_eq!(
            text_of(&add("notes/.git").await),
            "Library source \"notes/.git\" cannot address repository metadata."
        );
        let added = body_of(&add("notes").await);
        assert_eq!(added["path"], "notes");
        assert_eq!(added["commitSha"].as_str().unwrap().len(), 40);
        let listed = body_of(
            &call_as(
                &state,
                "member",
                "saint_project_library_list",
                json!({"projectId": "hub", "relativePath": "notes"}),
            )
            .await,
        );
        let names: Vec<&str> = listed["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"a.md"), "{listed}");
        assert!(!names.contains(&"node_modules"), "{listed}");
        assert!(!names.contains(&".git"), "{listed}");
        let _ = std::fs::remove_dir_all(tmp);
    }
}
