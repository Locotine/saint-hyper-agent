//! Phase 4 native Orchestration & Flow routes backed by `saint-core` and `saint-sqlite`.

use std::convert::Infallible;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{
        IntoResponse, Response,
        sse::{Event as SseEvent, KeepAlive, Sse},
    },
};
use futures_util::StreamExt;
use saint_contracts::validate_model_selection_effort;
use saint_core::{
    flow_dag::{FlowSpecInput, validate_flow_dag},
    orchestration::{
        OrchestrationCommand, OrchestrationEvent, OrchestrationSnapshot, apply, decide,
    },
};
use saint_providers::{ProviderEvent, StartTurnRequest};
use saint_sqlite::{NewOrchestrationEvent, SqliteStore};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::AppState;

/// Replays all recognizable `OrchestrationEvent` rows from `orchestration_events`
/// into a fresh in-memory snapshot at server startup.
pub fn replay_snapshot_from_sqlite(db_path: &Path) -> OrchestrationSnapshot {
    let mut snapshot = OrchestrationSnapshot::default();
    let Ok(store) = SqliteStore::open_read_only(db_path) else {
        return snapshot;
    };
    let Ok(rows) = store.list_all_orchestration_events() else {
        return snapshot;
    };
    for row in rows {
        if let Ok(event) = serde_json::from_str::<OrchestrationEvent>(&row.payload_json) {
            apply(&mut snapshot, &event);
        }
    }
    snapshot
}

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

pub async fn stream_turn_handler(
    State(state): State<Arc<AppState>>,
    Json(request): Json<StartTurnRequest>,
) -> Response {
    if let Err(err) = validate_model_selection_effort(&request.model_selection, false, Some("Turn"))
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response();
    }
    let Some(adapter) = state.providers.get(request.model_selection.provider) else {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(serde_json::json!({
                "error": format!(
                    "Provider {:?} is not yet registered in saint-server (Rust).",
                    request.model_selection.provider
                )
            })),
        )
            .into_response();
    };

    let (tx, rx) = mpsc::channel::<ProviderEvent>(32);
    let turn_id = request.turn_id.clone();
    tokio::spawn(async move {
        if let Err(err) = adapter.start_turn(request, tx.clone()).await {
            let _ = tx
                .send(ProviderEvent::TurnFailed {
                    turn_id,
                    message: err.to_string(),
                })
                .await;
        }
    });

    let stream = ReceiverStream::new(rx).map(|event| {
        let data = serde_json::to_string(&event).unwrap_or_else(|_| "{}".to_string());
        Ok::<SseEvent, Infallible>(SseEvent::default().data(data))
    });

    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}
