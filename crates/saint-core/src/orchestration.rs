//! Pure event-sourced Orchestration decider & in-memory projection (Phase 4).

use std::collections::HashMap;

use saint_contracts::{
    ModelSelection, ModelSelectionEffortError, RuntimeMode, validate_model_selection_effort,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum OrchestrationCommand {
    #[serde(rename = "project.create")]
    ProjectCreate {
        project_id: String,
        title: String,
        workspace_root: String,
        created_at: String,
    },
    #[serde(rename = "thread.create")]
    ThreadCreate {
        thread_id: String,
        project_id: String,
        title: String,
        model_selection: ModelSelection,
        runtime_mode: RuntimeMode,
        created_at: String,
    },
    #[serde(rename = "thread.turn.start")]
    ThreadTurnStart {
        thread_id: String,
        turn_id: String,
        prompt: String,
        model_selection: Option<ModelSelection>,
        created_at: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum OrchestrationEvent {
    #[serde(rename = "project.created")]
    ProjectCreated {
        project_id: String,
        title: String,
        workspace_root: String,
        created_at: String,
    },
    #[serde(rename = "thread.created")]
    ThreadCreated {
        thread_id: String,
        project_id: String,
        title: String,
        model_selection: ModelSelection,
        runtime_mode: RuntimeMode,
        created_at: String,
    },
    #[serde(rename = "thread.turn.started")]
    ThreadTurnStarted {
        thread_id: String,
        turn_id: String,
        prompt: String,
        model_selection: ModelSelection,
        created_at: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectState {
    pub project_id: String,
    pub title: String,
    pub workspace_root: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadState {
    pub thread_id: String,
    pub project_id: String,
    pub title: String,
    pub model_selection: ModelSelection,
    pub runtime_mode: RuntimeMode,
    pub turn_count: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct OrchestrationSnapshot {
    pub projects: HashMap<String, ProjectState>,
    pub threads: HashMap<String, ThreadState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DeciderError {
    #[error("Project already exists: {0}")]
    ProjectAlreadyExists(String),
    #[error("Project not found: {0}")]
    ProjectNotFound(String),
    #[error("Thread already exists: {0}")]
    ThreadAlreadyExists(String),
    #[error("Thread not found: {0}")]
    ThreadNotFound(String),
    #[error("Prompt must not be empty.")]
    EmptyPrompt,
    #[error(transparent)]
    ModelEffort(#[from] ModelSelectionEffortError),
}

/// Pure command decider: validates invariants and emits domain events without mutating state.
pub fn decide(
    snapshot: &OrchestrationSnapshot,
    command: OrchestrationCommand,
    requires_effort: impl Fn(&ModelSelection) -> bool,
) -> Result<Vec<OrchestrationEvent>, DeciderError> {
    match command {
        OrchestrationCommand::ProjectCreate {
            project_id,
            title,
            workspace_root,
            created_at,
        } => {
            if snapshot.projects.contains_key(&project_id) {
                return Err(DeciderError::ProjectAlreadyExists(project_id));
            }
            Ok(vec![OrchestrationEvent::ProjectCreated {
                project_id,
                title,
                workspace_root,
                created_at,
            }])
        }
        OrchestrationCommand::ThreadCreate {
            thread_id,
            project_id,
            title,
            model_selection,
            runtime_mode,
            created_at,
        } => {
            if !snapshot.projects.contains_key(&project_id) {
                return Err(DeciderError::ProjectNotFound(project_id));
            }
            if snapshot.threads.contains_key(&thread_id) {
                return Err(DeciderError::ThreadAlreadyExists(thread_id));
            }
            validate_model_selection_effort(
                &model_selection,
                requires_effort(&model_selection),
                Some("Thread"),
            )?;
            Ok(vec![OrchestrationEvent::ThreadCreated {
                thread_id,
                project_id,
                title,
                model_selection,
                runtime_mode,
                created_at,
            }])
        }
        OrchestrationCommand::ThreadTurnStart {
            thread_id,
            turn_id,
            prompt,
            model_selection,
            created_at,
        } => {
            if prompt.trim().is_empty() {
                return Err(DeciderError::EmptyPrompt);
            }
            let thread = snapshot
                .threads
                .get(&thread_id)
                .ok_or_else(|| DeciderError::ThreadNotFound(thread_id.clone()))?;
            let effective = model_selection.unwrap_or_else(|| thread.model_selection.clone());
            validate_model_selection_effort(
                &effective,
                requires_effort(&effective),
                Some("Turn"),
            )?;
            Ok(vec![OrchestrationEvent::ThreadTurnStarted {
                thread_id,
                turn_id,
                prompt,
                model_selection: effective,
                created_at,
            }])
        }
    }
}

/// Applies one domain event to the in-memory projection.
pub fn apply(snapshot: &mut OrchestrationSnapshot, event: &OrchestrationEvent) {
    match event {
        OrchestrationEvent::ProjectCreated {
            project_id,
            title,
            workspace_root,
            ..
        } => {
            snapshot.projects.insert(
                project_id.clone(),
                ProjectState {
                    project_id: project_id.clone(),
                    title: title.clone(),
                    workspace_root: workspace_root.clone(),
                },
            );
        }
        OrchestrationEvent::ThreadCreated {
            thread_id,
            project_id,
            title,
            model_selection,
            runtime_mode,
            ..
        } => {
            snapshot.threads.insert(
                thread_id.clone(),
                ThreadState {
                    thread_id: thread_id.clone(),
                    project_id: project_id.clone(),
                    title: title.clone(),
                    model_selection: model_selection.clone(),
                    runtime_mode: *runtime_mode,
                    turn_count: 0,
                },
            );
        }
        OrchestrationEvent::ThreadTurnStarted {
            thread_id,
            model_selection,
            ..
        } => {
            if let Some(thread) = snapshot.threads.get_mut(thread_id) {
                thread.model_selection = model_selection.clone();
                thread.turn_count += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use saint_contracts::ProviderKind;
    use serde_json::{Map, Value};

    fn codex_high() -> ModelSelection {
        let mut opts = Map::new();
        opts.insert("reasoningEffort".to_string(), Value::String("high".to_string()));
        ModelSelection {
            provider: ProviderKind::Codex,
            instance_id: None,
            model: "gpt-5.4".to_string(),
            options: Some(opts),
            supports_auto_mode: None,
        }
    }

    #[test]
    fn decides_and_replays_project_thread_and_turn() {
        let mut snapshot = OrchestrationSnapshot::default();
        let ev1 = decide(
            &snapshot,
            OrchestrationCommand::ProjectCreate {
                project_id: "p1".to_string(),
                title: "Saint".to_string(),
                workspace_root: "/repo".to_string(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
            },
            |_| true,
        )
        .expect("project create");
        for ev in &ev1 {
            apply(&mut snapshot, ev);
        }

        let ev2 = decide(
            &snapshot,
            OrchestrationCommand::ThreadCreate {
                thread_id: "t1".to_string(),
                project_id: "p1".to_string(),
                title: "Hello".to_string(),
                model_selection: codex_high(),
                runtime_mode: RuntimeMode::ApprovalRequired,
                created_at: "2026-01-01T00:00:01Z".to_string(),
            },
            |_| true,
        )
        .expect("thread create");
        for ev in &ev2 {
            apply(&mut snapshot, ev);
        }

        let ev3 = decide(
            &snapshot,
            OrchestrationCommand::ThreadTurnStart {
                thread_id: "t1".to_string(),
                turn_id: "turn-1".to_string(),
                prompt: "Build Rust server".to_string(),
                model_selection: None,
                created_at: "2026-01-01T00:00:02Z".to_string(),
            },
            |_| true,
        )
        .expect("turn start");
        for ev in &ev3 {
            apply(&mut snapshot, ev);
        }

        assert_eq!(snapshot.threads["t1"].turn_count, 1);
    }
}
