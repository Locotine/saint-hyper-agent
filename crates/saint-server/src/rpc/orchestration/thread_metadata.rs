//! Thread metadata the TypeScript decider derives for `thread.create` / `thread.fork.create` /
//! `thread.handoff.create` / `thread.meta.update`: associated-worktree metadata, the group
//! container override, and the authoritative goal timestamps.
//!
//! Port of `resolveCreatedThreadWorkspaceMetadata`, `resolveThreadWorkspaceMetadataPatch` and
//! `resolveThreadGoalPatch` (apps/server/src/orchestration/decider.ts), the
//! `deriveAssociatedWorktreeMetadata(Patch)` helpers (packages/shared/src/threadWorkspace.ts),
//! `isGroupContainerKind` (packages/shared/src/projectContainers.ts) and the `requireThread`
//! invariants (commandInvariants.ts).

use chrono::{DateTime, Utc};
use rusqlite::OptionalExtension;
use serde_json::{Map, Value};

use crate::{rpc_ws::RpcError, AppState};

/// A command field the TypeScript schema marks `optional(NullOr(...))`: `None` when absent
/// (`undefined`), `Some(None)` when `null`.
pub(crate) type FieldPatch = Option<Option<String>>;

/// Most goal achievements a thread keeps (`THREAD_GOAL_ACHIEVEMENTS_MAX_COUNT`).
const THREAD_GOAL_ACHIEVEMENTS_MAX_COUNT: usize = 20;

pub(crate) fn invariant_error(command_type: &str, detail: impl std::fmt::Display) -> RpcError {
    RpcError::with_code(
        format!("Orchestration command invariant failed ({command_type}): {detail}"),
        "ORCHESTRATION_COMMAND_REJECTED",
    )
}

/// `requireThread` (and `requireThreadNotArchived` when `require_unarchived`): the live thread
/// detail, or the decider's invariant error. `Ok(None)` only without a database.
pub(crate) fn require_thread(
    state: &AppState,
    command_type: &str,
    thread_id: &str,
    require_unarchived: bool,
) -> Result<Option<Value>, RpcError> {
    let Some(db) = &state.db else {
        return Ok(None);
    };
    let guard = db
        .lock()
        .map_err(|_| RpcError::new("Saint database is unavailable."))?;
    let deleted_at: Option<Option<String>> = guard
        .connection()
        .query_row(
            "SELECT deleted_at FROM projection_threads WHERE thread_id = ?1",
            [thread_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| RpcError::new(e.to_string()))?;
    let thread = match deleted_at {
        None => None,
        Some(Some(_)) => {
            return Err(invariant_error(
                command_type,
                format!(
                    "Thread '{thread_id}' was deleted and cannot handle command '{command_type}'."
                ),
            ))
        }
        Some(None) => guard
            .get_thread_json(thread_id)
            .map_err(|e| RpcError::new(e.to_string()))?,
    };
    let Some(thread) = thread else {
        return Err(invariant_error(
            command_type,
            format!("Thread '{thread_id}' does not exist for command '{command_type}'."),
        ));
    };
    if require_unarchived && !thread["archivedAt"].is_null() {
        return Err(invariant_error(
            command_type,
            format!(
                "Thread '{thread_id}' is already archived and cannot handle command '{command_type}'."
            ),
        ));
    }
    Ok(Some(thread))
}

/// `isGroupContainerKind`: Studio and group projects hold no worktree or branch.
pub(crate) fn is_group_container_kind(kind: Option<&str>) -> bool {
    matches!(kind, Some("group" | "studio"))
}

/// The kind of `project_id`, when it exists.
pub(crate) fn project_kind(state: &AppState, project_id: &str) -> Option<String> {
    let db = state.db.as_ref()?.lock().ok()?;
    let project = db.get_project_json(project_id).ok()??;
    project["kind"].as_str().map(ToString::to_string)
}

pub(crate) fn field_patch(payload: &Value, key: &str) -> FieldPatch {
    payload
        .get(key)
        .map(|v| v.as_str().map(ToString::to_string))
}

fn truthy(value: Option<&str>) -> bool {
    value.is_some_and(|v| !v.is_empty())
}

#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct AssociatedWorktree {
    pub path: Option<String>,
    pub branch: Option<String>,
    pub r#ref: Option<String>,
}

/// `deriveAssociatedWorktreeMetadata`: explicit values win (even `null`); otherwise a
/// worktree thread is associated with its own worktree and branch.
pub(crate) fn derive_associated_worktree_metadata(
    branch: Option<&str>,
    worktree_path: Option<&str>,
    associated_path: &FieldPatch,
    associated_branch: &FieldPatch,
    associated_ref: &FieldPatch,
) -> AssociatedWorktree {
    let derived_branch = if truthy(worktree_path) {
        branch.map(ToString::to_string)
    } else {
        None
    };
    AssociatedWorktree {
        path: match associated_path {
            Some(v) => v.clone(),
            None => worktree_path.map(ToString::to_string),
        },
        branch: match associated_branch {
            Some(v) => v.clone(),
            None => derived_branch.clone(),
        },
        r#ref: match (associated_ref, associated_branch) {
            (Some(v), _) => v.clone(),
            (None, Some(v)) => v.clone(),
            (None, None) => derived_branch,
        },
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct AssociatedWorktreePatch {
    pub path: FieldPatch,
    pub branch: FieldPatch,
    pub r#ref: FieldPatch,
}

/// `deriveAssociatedWorktreeMetadataPatch`: only the fields the command implies.
pub(crate) fn derive_associated_worktree_metadata_patch(
    branch: &FieldPatch,
    worktree_path: &FieldPatch,
    associated_path: &FieldPatch,
    associated_branch: &FieldPatch,
    associated_ref: &FieldPatch,
) -> AssociatedWorktreePatch {
    // `worktreePath !== undefined && worktreePath !== null`.
    let worktree_set = matches!(worktree_path, Some(Some(_)));
    let branch_value = branch.clone().flatten();
    AssociatedWorktreePatch {
        path: match associated_path {
            Some(v) => Some(v.clone()),
            None if worktree_set => worktree_path.clone(),
            None => None,
        },
        branch: match associated_branch {
            Some(v) => Some(v.clone()),
            None if worktree_set => Some(branch_value.clone()),
            None => None,
        },
        r#ref: match (associated_ref, associated_branch) {
            (Some(v), _) => Some(v.clone()),
            (None, Some(v)) => Some(v.clone()),
            (None, None) if worktree_set => Some(branch_value),
            (None, None) => None,
        },
    }
}

/// Workspace fields of a created thread (`resolveCreatedThreadWorkspaceMetadata` plus the
/// `createBranchFlowCompleted` override of the three create commands).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CreatedThreadWorkspace {
    pub env_mode: String,
    pub branch: Option<String>,
    pub worktree_path: Option<String>,
    pub working_directory: Option<String>,
    pub associated: AssociatedWorktree,
    pub create_branch_flow_completed: bool,
}

pub(crate) fn resolve_created_thread_workspace(
    project_kind: Option<&str>,
    payload: &Value,
) -> CreatedThreadWorkspace {
    let branch = payload.get("branch").and_then(Value::as_str);
    let worktree_path = payload.get("worktreePath").and_then(Value::as_str);
    let working_directory = field_patch(payload, "workingDirectory");
    if is_group_container_kind(project_kind) {
        // Older Studio clients sent "Use a folder" through worktreePath: keep that folder
        // while stripping its worktree semantics.
        return CreatedThreadWorkspace {
            env_mode: "local".to_string(),
            branch: None,
            worktree_path: None,
            working_directory: match working_directory {
                Some(v) => v,
                None => worktree_path.map(ToString::to_string),
            },
            associated: AssociatedWorktree::default(),
            create_branch_flow_completed: false,
        };
    }
    CreatedThreadWorkspace {
        env_mode: payload
            .get("envMode")
            .and_then(Value::as_str)
            .unwrap_or("local")
            .to_string(),
        branch: branch.map(ToString::to_string),
        worktree_path: worktree_path.map(ToString::to_string),
        working_directory: working_directory.flatten(),
        associated: derive_associated_worktree_metadata(
            branch,
            worktree_path,
            &field_patch(payload, "associatedWorktreePath"),
            &field_patch(payload, "associatedWorktreeBranch"),
            &field_patch(payload, "associatedWorktreeRef"),
        ),
        create_branch_flow_completed: payload
            .get("createBranchFlowCompleted")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

/// Workspace fields of a `thread.meta.update` (`resolveThreadWorkspaceMetadataPatch`).
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct ThreadWorkspacePatch {
    pub env_mode: Option<String>,
    pub branch: FieldPatch,
    pub worktree_path: FieldPatch,
    pub working_directory: FieldPatch,
    pub associated: AssociatedWorktreePatch,
    pub create_branch_flow_completed: Option<bool>,
}

pub(crate) fn resolve_thread_workspace_patch(
    project_kind: Option<&str>,
    payload: &Value,
    current_thread: &Value,
) -> ThreadWorkspacePatch {
    let branch = field_patch(payload, "branch");
    let worktree_path = field_patch(payload, "worktreePath");
    let working_directory = field_patch(payload, "workingDirectory");
    if is_group_container_kind(project_kind) {
        let next_working_directory = match working_directory {
            Some(v) => v,
            None => match worktree_path.clone().flatten().filter(|p| !p.is_empty()) {
                Some(p) => Some(p),
                None => current_thread["workingDirectory"]
                    .as_str()
                    .or_else(|| current_thread["worktreePath"].as_str())
                    .map(ToString::to_string),
            },
        };
        return ThreadWorkspacePatch {
            env_mode: Some("local".to_string()),
            branch: Some(None),
            worktree_path: Some(None),
            working_directory: Some(next_working_directory),
            associated: AssociatedWorktreePatch {
                path: Some(None),
                branch: Some(None),
                r#ref: Some(None),
            },
            create_branch_flow_completed: Some(false),
        };
    }
    ThreadWorkspacePatch {
        env_mode: payload
            .get("envMode")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        associated: derive_associated_worktree_metadata_patch(
            &branch,
            &worktree_path,
            &field_patch(payload, "associatedWorktreePath"),
            &field_patch(payload, "associatedWorktreeBranch"),
            &field_patch(payload, "associatedWorktreeRef"),
        ),
        branch,
        worktree_path,
        working_directory,
        create_branch_flow_completed: payload
            .get("createBranchFlowCompleted")
            .and_then(Value::as_bool),
    }
}

impl ThreadWorkspacePatch {
    /// Adds the patch to a `thread.meta-updated` payload (absent fields stay absent).
    pub(crate) fn write_event_fields(&self, obj: &mut Map<String, Value>) {
        if let Some(env) = &self.env_mode {
            obj.insert("envMode".into(), Value::String(env.clone()));
        }
        for (key, value) in [
            ("branch", &self.branch),
            ("worktreePath", &self.worktree_path),
            ("workingDirectory", &self.working_directory),
            ("associatedWorktreePath", &self.associated.path),
            ("associatedWorktreeBranch", &self.associated.branch),
            ("associatedWorktreeRef", &self.associated.r#ref),
        ] {
            if let Some(v) = value {
                obj.insert(key.into(), opt_string(v));
            }
        }
        if let Some(done) = self.create_branch_flow_completed {
            obj.insert("createBranchFlowCompleted".into(), Value::Bool(done));
        }
    }

    /// The projection's `createBranchFlowCompleted`: explicit, else reset to `false` when the
    /// branch changes.
    pub(crate) fn projected_create_branch_flow_completed(
        &self,
        current_thread: &Value,
    ) -> Option<bool> {
        if self.create_branch_flow_completed.is_some() {
            return self.create_branch_flow_completed;
        }
        match &self.branch {
            Some(next) if next.as_deref() != current_thread["branch"].as_str() => Some(false),
            _ => None,
        }
    }
}

pub(crate) fn opt_string(value: &Option<String>) -> Value {
    value.clone().map(Value::String).unwrap_or(Value::Null)
}

fn parse_ms(value: Option<&str>) -> Option<i64> {
    DateTime::parse_from_rfc3339(value?)
        .ok()
        .map(|d| d.timestamp_millis())
}

pub(crate) fn iso_from_ms(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Goal fields of a `thread.meta.update` (`resolveThreadGoalPatch`).
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct ThreadGoalPatch {
    pub goal: Option<String>,
    pub goal_started_at: FieldPatch,
    pub goal_paused_at: FieldPatch,
    pub goal_achievements: Option<Value>,
}

/// `goalAchieved` records an achievement and clears the goal; a goal change wins over
/// `goalPaused`; a new goal starts the clock, an edit keeps it, clearing resets it. Pause
/// freezes the clock and resume rebases `goalStartedAt` past the paused span.
pub(crate) fn resolve_thread_goal_patch(
    payload: &Value,
    current_thread: &Value,
    occurred_at: &str,
) -> ThreadGoalPatch {
    let active_goal = current_thread["goal"].as_str().unwrap_or("").trim();
    let started_ms = parse_ms(current_thread["goalStartedAt"].as_str());
    let paused_at = current_thread["goalPausedAt"].as_str();
    let paused_ms = parse_ms(paused_at);
    let occurred_ms = parse_ms(Some(occurred_at));
    if payload.get("goalAchieved").and_then(Value::as_bool) == Some(true) {
        if active_goal.is_empty() {
            return ThreadGoalPatch::default();
        }
        let end_ms = paused_ms.or(occurred_ms);
        let elapsed_ms = match (started_ms, end_ms) {
            (Some(start), Some(end)) => Value::from((end - start).max(0)),
            _ => Value::Null,
        };
        let mut achievements = current_thread["goalAchievements"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        achievements.push(serde_json::json!({
            "goal": active_goal,
            "achievedAt": occurred_at,
            "elapsedMs": elapsed_ms,
            "turnId": current_thread.pointer("/latestTurn/turnId").cloned().unwrap_or(Value::Null),
        }));
        let excess = achievements
            .len()
            .saturating_sub(THREAD_GOAL_ACHIEVEMENTS_MAX_COUNT);
        achievements.drain(..excess);
        return ThreadGoalPatch {
            goal: Some(String::new()),
            goal_started_at: Some(None),
            goal_paused_at: Some(None),
            goal_achievements: Some(Value::Array(achievements)),
        };
    }
    if let Some(goal) = payload.get("goal").and_then(Value::as_str) {
        if goal.trim().is_empty() {
            return ThreadGoalPatch {
                goal: Some(goal.to_string()),
                goal_started_at: Some(None),
                goal_paused_at: Some(None),
                goal_achievements: None,
            };
        }
        if !active_goal.is_empty() {
            return ThreadGoalPatch {
                goal: Some(goal.to_string()),
                ..ThreadGoalPatch::default()
            };
        }
        return ThreadGoalPatch {
            goal: Some(goal.to_string()),
            goal_started_at: Some(Some(occurred_at.to_string())),
            goal_paused_at: Some(None),
            goal_achievements: None,
        };
    }
    let Some(pause) = payload.get("goalPaused").and_then(Value::as_bool) else {
        return ThreadGoalPatch::default();
    };
    if active_goal.is_empty() {
        return ThreadGoalPatch::default();
    }
    if pause {
        return if paused_at.is_none() {
            ThreadGoalPatch {
                goal_paused_at: Some(Some(occurred_at.to_string())),
                ..ThreadGoalPatch::default()
            }
        } else {
            ThreadGoalPatch::default()
        };
    }
    if paused_at.is_none() {
        return ThreadGoalPatch::default();
    }
    let rebased = match (started_ms, paused_ms, occurred_ms) {
        (Some(start), Some(paused), Some(occurred)) => {
            iso_from_ms(occurred - (paused - start).max(0))
        }
        _ => occurred_at.to_string(),
    };
    ThreadGoalPatch {
        goal_started_at: Some(Some(rebased)),
        goal_paused_at: Some(None),
        ..ThreadGoalPatch::default()
    }
}

impl ThreadGoalPatch {
    pub(crate) fn write_event_fields(&self, obj: &mut Map<String, Value>) {
        if let Some(goal) = &self.goal {
            obj.insert("goal".into(), Value::String(goal.clone()));
        }
        if let Some(v) = &self.goal_started_at {
            obj.insert("goalStartedAt".into(), opt_string(v));
        }
        if let Some(v) = &self.goal_paused_at {
            obj.insert("goalPausedAt".into(), opt_string(v));
        }
        if let Some(v) = &self.goal_achievements {
            obj.insert("goalAchievements".into(), v.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn s(v: &str) -> FieldPatch {
        Some(Some(v.to_string()))
    }

    #[test]
    fn associated_worktree_derives_from_worktree_unless_explicit() {
        let derived =
            derive_associated_worktree_metadata(Some("feat"), Some("/wt"), &None, &None, &None);
        assert_eq!(
            derived,
            AssociatedWorktree {
                path: Some("/wt".into()),
                branch: Some("feat".into()),
                r#ref: Some("feat".into()),
            }
        );
        // No worktree: branch alone is not an association.
        assert_eq!(
            derive_associated_worktree_metadata(Some("feat"), None, &None, &None, &None),
            AssociatedWorktree::default()
        );
        // Explicit null wins over the worktree; an explicit branch seeds the ref.
        let explicit = derive_associated_worktree_metadata(
            Some("feat"),
            Some("/wt"),
            &Some(None),
            &s("other"),
            &None,
        );
        assert_eq!(explicit.path, None);
        assert_eq!(explicit.branch.as_deref(), Some("other"));
        assert_eq!(explicit.r#ref.as_deref(), Some("other"));
    }

    #[test]
    fn associated_worktree_patch_only_names_implied_fields() {
        assert_eq!(
            derive_associated_worktree_metadata_patch(&s("b"), &None, &None, &None, &None),
            AssociatedWorktreePatch::default()
        );
        // A null worktree clears nothing by itself.
        assert_eq!(
            derive_associated_worktree_metadata_patch(&s("b"), &Some(None), &None, &None, &None),
            AssociatedWorktreePatch::default()
        );
        let patch =
            derive_associated_worktree_metadata_patch(&None, &s("/wt"), &None, &None, &None);
        assert_eq!(patch.path, s("/wt"));
        assert_eq!(patch.branch, Some(None));
        assert_eq!(patch.r#ref, Some(None));
        let patch = derive_associated_worktree_metadata_patch(&None, &None, &None, &s("x"), &None);
        assert_eq!(patch.path, None);
        assert_eq!(patch.branch, s("x"));
        assert_eq!(patch.r#ref, s("x"));
    }

    #[test]
    fn group_containers_strip_worktree_semantics() {
        let created = resolve_created_thread_workspace(
            Some("studio"),
            &json!({ "envMode": "worktree", "branch": "b", "worktreePath": "/folder",
                     "associatedWorktreePath": "/a", "createBranchFlowCompleted": true }),
        );
        assert_eq!(created.env_mode, "local");
        assert_eq!(created.branch, None);
        assert_eq!(created.worktree_path, None);
        assert_eq!(created.working_directory.as_deref(), Some("/folder"));
        assert_eq!(created.associated, AssociatedWorktree::default());
        assert!(!created.create_branch_flow_completed);

        let patch = resolve_thread_workspace_patch(
            Some("group"),
            &json!({ "branch": "b" }),
            &json!({ "workingDirectory": null, "worktreePath": "/old" }),
        );
        assert_eq!(patch.working_directory, s("/old"));
        assert_eq!(patch.branch, Some(None));
        assert_eq!(patch.create_branch_flow_completed, Some(false));
    }

    #[test]
    fn goal_patch_matches_typescript_clock_rules() {
        let at = "2026-01-01T00:10:00.000Z";
        let idle = json!({});
        let set = resolve_thread_goal_patch(&json!({ "goal": "ship" }), &idle, at);
        assert_eq!(set.goal_started_at, s(at));
        let running = json!({ "goal": "ship", "goalStartedAt": "2026-01-01T00:00:00.000Z" });
        let edit = resolve_thread_goal_patch(&json!({ "goal": "ship it" }), &running, at);
        assert_eq!(edit.goal_started_at, None);
        let pause = resolve_thread_goal_patch(&json!({ "goalPaused": true }), &running, at);
        assert_eq!(pause.goal_paused_at, s(at));
        let paused = json!({ "goal": "ship", "goalStartedAt": "2026-01-01T00:00:00.000Z",
                             "goalPausedAt": "2026-01-01T00:04:00.000Z" });
        let resume = resolve_thread_goal_patch(&json!({ "goalPaused": false }), &paused, at);
        assert_eq!(resume.goal_started_at, s("2026-01-01T00:06:00.000Z"));
        assert_eq!(resume.goal_paused_at, Some(None));
        let achieved = resolve_thread_goal_patch(&json!({ "goalAchieved": true }), &paused, at);
        assert_eq!(achieved.goal.as_deref(), Some(""));
        assert_eq!(
            achieved.goal_achievements.unwrap()[0]["elapsedMs"],
            json!(240_000)
        );
    }

    mod dispatch {
        use std::sync::Arc;

        use serde_json::{json, Value};
        use uuid::Uuid;

        use crate::{rpc::orchestration::dispatch_command, AppState};

        fn test_state() -> Arc<AppState> {
            let path =
                std::env::temp_dir().join(format!("saint-thread-meta-{}.sqlite", Uuid::new_v4()));
            Arc::new(AppState::with_db(None, Some(path)))
        }

        async fn dispatch(state: &Arc<AppState>, mut command: Value) -> Result<Value, String> {
            command["commandId"] = json!(format!("cmd-{}", Uuid::new_v4()));
            dispatch_command(state.clone(), command)
                .await
                .map_err(|e| e.message)
        }

        async fn create_project(state: &Arc<AppState>) -> String {
            let project_id = format!("p-{}", Uuid::new_v4());
            let root = std::env::temp_dir().join(format!("saint-thread-root-{}", Uuid::new_v4()));
            dispatch(
                state,
                json!({ "type": "project.create", "projectId": project_id, "title": "P",
                        "workspaceRoot": root.to_string_lossy(),
                        "createWorkspaceRootIfMissing": true }),
            )
            .await
            .unwrap();
            project_id
        }

        fn thread(state: &AppState, thread_id: &str) -> Value {
            state
                .db
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .get_thread_json(thread_id)
                .unwrap()
                .unwrap()
        }

        #[tokio::test]
        async fn create_and_fork_persist_workspace_and_sidechat_metadata() {
            let state = test_state();
            let project_id = create_project(&state).await;
            let thread_id = format!("t-{}", Uuid::new_v4());
            dispatch(
                &state,
                json!({ "type": "thread.create", "threadId": thread_id, "projectId": project_id,
                        "title": "T", "envMode": "worktree", "branch": "feat",
                        "worktreePath": "/wt/feat",
                        "lastKnownPr": { "number": 3, "state": "open", "url": "u" } }),
            )
            .await
            .unwrap();
            let t = thread(&state, &thread_id);
            assert_eq!(t["associatedWorktreePath"], "/wt/feat");
            assert_eq!(t["associatedWorktreeBranch"], "feat");
            assert!(t["workingDirectory"].is_null());
            assert_eq!(t["lastKnownPr"]["number"], 3);
            assert!(t["sidechatLastActivityAt"].is_null());

            let fork_id = format!("t-{}", Uuid::new_v4());
            dispatch(
                &state,
                json!({ "type": "thread.fork.create", "threadId": fork_id,
                        "projectId": project_id, "sourceThreadId": thread_id,
                        "sidechatSourceThreadId": thread_id, "title": "Fork",
                        "branch": null, "worktreePath": null }),
            )
            .await
            .unwrap();
            let fork = thread(&state, &fork_id);
            assert_eq!(fork["sidechatSourceThreadId"], json!(thread_id));
            assert_eq!(fork["sidechatLastActivityAt"], fork["createdAt"]);
            assert!(fork["sidechatExpiredAt"].is_null());
        }

        #[tokio::test]
        async fn meta_update_persists_typescript_fields() {
            let state = test_state();
            let project_id = create_project(&state).await;
            let thread_id = format!("t-{}", Uuid::new_v4());
            dispatch(
                &state,
                json!({ "type": "thread.create", "threadId": thread_id, "projectId": project_id,
                        "title": "T", "branch": "main", "worktreePath": null,
                        "createBranchFlowCompleted": true }),
            )
            .await
            .unwrap();

            let err = dispatch(
                &state,
                json!({ "type": "thread.meta.update", "threadId": "t-missing", "title": "x" }),
            )
            .await
            .unwrap_err();
            assert_eq!(
                err,
                "Orchestration command invariant failed (thread.meta.update): Thread 't-missing' does not exist for command 'thread.meta.update'."
            );
            let err = dispatch(
                &state,
                json!({ "type": "thread.meta.update", "threadId": thread_id,
                        "providerHandoffStopsBackgroundTasks": true }),
            )
            .await
            .unwrap_err();
            assert!(err.ends_with(
                "Stopping background tasks is only allowed as part of a provider handoff."
            ));

            let mut rx = state.events.orchestration.subscribe();
            dispatch(
                &state,
                json!({ "type": "thread.meta.update", "threadId": thread_id,
                        "branch": "feat", "worktreePath": "/wt/feat", "isSettled": true,
                        "lastKnownPr": { "number": 9, "state": "merged", "url": "u" },
                        "pinnedMessages": [], "goal": "ship it" }),
            )
            .await
            .unwrap();
            let event = rx.try_recv().unwrap();
            assert_eq!(event["type"], "thread.meta-updated");
            assert_eq!(event["payload"]["associatedWorktreePath"], "/wt/feat");
            assert!(event["payload"]["settledAt"].is_string());
            let t = thread(&state, &thread_id);
            assert_eq!(t["branch"], "feat");
            assert_eq!(t["associatedWorktreeBranch"], "feat");
            // A branch change without an explicit value resets the flow (TS projector).
            assert_eq!(t["createBranchFlowCompleted"], false);
            assert_eq!(t["lastKnownPr"]["number"], 9);
            assert!(t["settledAt"].is_string());
            assert_eq!(t["goal"], "ship it");
            assert!(t["goalStartedAt"].is_string());

            // A snooze reminder that is not due yet is rejected.
            dispatch(
                &state,
                json!({ "type": "thread.meta.update", "threadId": thread_id,
                        "snoozedUntil": "2999-01-01T00:00:00.000Z" }),
            )
            .await
            .unwrap();
            let err = dispatch(
                &state,
                json!({ "type": "thread.meta.update", "threadId": thread_id,
                        "snoozedUntil": null,
                        "expectedSnoozedUntil": "2999-01-01T00:00:00.000Z" }),
            )
            .await
            .unwrap_err();
            assert!(err.ends_with(&format!("Thread '{thread_id}' snooze reminder is not due.")));
            let err = dispatch(
                &state,
                json!({ "type": "thread.meta.update", "threadId": thread_id,
                        "snoozedUntil": null,
                        "expectedSnoozedUntil": "2998-01-01T00:00:00.000Z" }),
            )
            .await
            .unwrap_err();
            assert!(err.ends_with("snooze deadline changed before expiry."));
            dispatch(
                &state,
                json!({ "type": "thread.meta.update", "threadId": thread_id,
                        "isSettled": false }),
            )
            .await
            .unwrap();
            assert!(thread(&state, &thread_id)["settledAt"].is_null());
        }
    }
}
