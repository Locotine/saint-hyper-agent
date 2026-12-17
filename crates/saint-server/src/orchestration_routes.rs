//! Phase 4 native Orchestration & Flow routes backed by `saint-core` and `saint-sqlite`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use saint_core::{
    flow_dag::{FlowSpecInput, validate_flow_dag},
    orchestration::{OrchestrationCommand, OrchestrationEvent, apply, decide},
};
use saint_sqlite::{NewOrchestrationEvent, SqliteStore};

use crate::AppState;

static EVENT_COUNTER: AtomicU64 = AtomicU64::new(1);

fn event_metadata(event: &OrchestrationEvent) -> (&'static str, String, &'static str, String) {
    match event {
        OrchestrationEvent::ProjectCreated {
            project_id,
            created_at,
            ..
        } => ("project", project_id.clone(), "project.created", created_at.clone()),
        OrchestrationEvent::ThreadCreated {
            thread_id,
            created_at,
            ..
        } => ("thread", thread_id.clone(), "thread.created", created_at.clone()),
        OrchestrationEvent::ThreadTurnStarted {
            thread_id,
            created_at,
            ..
        } => (
            "thread",
            thread_id.clone(),
            "thread.turn.started",
            created_at.clone(),
        ),
    }
}

pub async fn dispatch_command_handler(
    State(state): State<Arc<AppState>>,
    Json(command): Json<OrchestrationCommand>,
) -> Response {
    let mut snapshot = state.orchestration.lock().await;
    let events = match decide(&snapshot, command, |_| true) {
        Ok(events) => events,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response();
        }
    };

    if let Some(db_path) = state.db_path.clone() {
        let to_persist = events.clone();
        let persist_result = tokio::task::spawn_blocking(move || -> Result<(), String> {
            let store = SqliteStore::open(&db_path).map_err(|e| e.to_string())?;
            for event in &to_persist {
                let (agg_kind, stream_id, event_type, occurred_at) = event_metadata(event);
                let existing = store
                    .list_orchestration_events_by_stream(agg_kind, &stream_id)
                    .map_err(|e| e.to_string())?;
                let next_version = (existing.len() as i64) + 1;
                let seq_id = EVENT_COUNTER.fetch_add(1, Ordering::Relaxed);
                let payload_json = serde_json::to_string(event).map_err(|e| e.to_string())?;
                store
                    .append_orchestration_event(&NewOrchestrationEvent {
                        event_id: format!("rs-ev-{stream_id}-{next_version}-{seq_id}"),
                        aggregate_kind: agg_kind.to_string(),
                        stream_id,
                        stream_version: next_version,
                        event_type: event_type.to_string(),
                        occurred_at,
                        command_id: None,
                        causation_event_id: None,
                        correlation_id: None,
                        actor_kind: "user".to_string(),
                        payload_json,
                        metadata_json: "{}".to_string(),
                    })
                    .map_err(|e| e.to_string())?;
            }
            Ok(())
        })
        .await;

        match persist_result {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "error": format!("Persistence failed: {err}") })),
                )
                    .into_response();
            }
            Err(err) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "error": format!("Worker failed: {err}") })),
                )
                    .into_response();
            }
        }
    }

    for event in &events {
        apply(&mut snapshot, event);
    }
    (StatusCode::OK, Json(serde_json::json!({ "events": events }))).into_response()
}

pub async fn snapshot_handler(State(state): State<Arc<AppState>>) -> Response {
    let snapshot = state.orchestration.lock().await;
    let projects: Vec<_> = snapshot
        .projects
        .values()
        .map(|p| {
            serde_json::json!({
                "projectId": p.project_id,
                "title": p.title,
                "workspaceRoot": p.workspace_root,
            })
        })
        .collect();
    let threads: Vec<_> = snapshot
        .threads
        .values()
        .map(|t| {
            serde_json::json!({
                "threadId": t.thread_id,
                "projectId": t.project_id,
                "title": t.title,
                "modelSelection": t.model_selection,
                "runtimeMode": t.runtime_mode,
                "turnCount": t.turn_count,
            })
        })
        .collect();
    Json(serde_json::json!({
        "projects": projects,
        "threads": threads,
        "providers": state.providers.get(saint_contracts::ProviderKind::Codex).is_some(),
    }))
    .into_response()
}

pub async fn validate_flow_handler(Json(spec): Json<FlowSpecInput>) -> Response {
    match validate_flow_dag(&spec, |_| true) {
        Ok(depths) => (
            StatusCode::OK,
            Json(serde_json::json!({ "valid": true, "depths": depths })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "valid": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}
