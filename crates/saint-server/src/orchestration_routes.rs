//! Phase 4 native Orchestration command dispatch route backed by `saint-core`.

use std::sync::Arc;

use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use saint_core::orchestration::{OrchestrationCommand, apply, decide};

use crate::AppState;

pub async fn dispatch_command_handler(
    State(state): State<Arc<AppState>>,
    Json(command): Json<OrchestrationCommand>,
) -> Response {
    let mut snapshot = state.orchestration.lock().await;
    match decide(&snapshot, command, |_| true) {
        Ok(events) => {
            for event in &events {
                apply(&mut snapshot, event);
            }
            (StatusCode::OK, Json(serde_json::json!({ "events": events }))).into_response()
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}
