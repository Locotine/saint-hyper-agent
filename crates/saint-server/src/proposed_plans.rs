//! Plans a provider proposes in plan mode (TypeScript `thread.proposed-plan.upsert` and the
//! plan handling of `ProviderRuntimeIngestion.ts`). A turn proposes one plan, which stays
//! actionable until a turn starts to implement it.

use saint_sqlite::SqliteStore;
use serde_json::{json, Value};

use crate::{
    rpc::orchestration::{emit_domain_event, emit_shell_thread_upserted, now_iso},
    AppState,
};

fn find(db: &SqliteStore, thread_id: &str, plan_id: &str) -> Option<Value> {
    let plans = db.list_thread_proposed_plans_json(thread_id).ok()?;
    plans.into_iter().find(|plan| plan["id"] == plan_id)
}

pub(crate) fn upsert(state: &AppState, thread_id: &str, plan: Value) {
    let saved = state.db.as_ref().and_then(|db| db.lock().ok()).map(|db| {
        db.upsert_thread_proposed_plan(
            plan["id"].as_str().unwrap_or_default(),
            thread_id,
            plan["turnId"].as_str(),
            plan["planMarkdown"].as_str().unwrap_or_default(),
            plan["implementedAt"].as_str(),
            plan["implementationThreadId"].as_str(),
            plan["createdAt"].as_str().unwrap_or_default(),
            plan["updatedAt"].as_str().unwrap_or_default(),
        )
    });
    if let Some(Err(error)) = saved {
        tracing::error!(thread_id, %error, "Failed to save a proposed plan");
        return;
    }
    let sequence = emit_domain_event(
        state,
        "thread",
        thread_id,
        "thread.proposed-plan-upserted",
        None,
        json!({ "threadId": thread_id, "proposedPlan": plan }),
    );
    emit_shell_thread_upserted(state, thread_id, sequence);
}

/// Saves the plan a turn proposed. Reporting the same plan twice changes nothing.
pub(crate) fn propose(state: &AppState, thread_id: &str, turn_id: &str, markdown: &str) {
    let markdown = markdown.trim();
    if markdown.is_empty() {
        return;
    }
    let now = now_iso();
    let id = format!("plan:{thread_id}:turn:{turn_id}");
    let existing = {
        let Some(db) = state.db.as_ref().and_then(|db| db.lock().ok()) else {
            return;
        };
        let existing = find(&db, thread_id, &id);
        if existing
            .as_ref()
            .is_some_and(|plan| plan["planMarkdown"] == markdown)
        {
            return;
        }
        crate::runtime_journal::record_proposed_plan(&db, thread_id, turn_id, &now, markdown);
        existing.unwrap_or(Value::Null)
    };
    let plan = json!({
        "id": id,
        "turnId": turn_id,
        "planMarkdown": markdown,
        "implementedAt": existing["implementedAt"],
        "implementationThreadId": existing["implementationThreadId"],
        "createdAt": existing["createdAt"].as_str().unwrap_or(&now),
        "updatedAt": now,
    });
    upsert(state, thread_id, plan);
}

/// The plan a turn start says it implements, once it is known to exist in the same project.
pub(crate) fn source_of(
    state: &AppState,
    thread_id: &str,
    command: &Value,
) -> Result<Option<Value>, String> {
    let source = &command["sourceProposedPlan"];
    if source.is_null() {
        return Ok(None);
    }
    let (Some(source_thread), Some(plan_id)) =
        (source["threadId"].as_str(), source["planId"].as_str())
    else {
        return Err("Invalid sourceProposedPlan.".to_string());
    };
    let Some(db) = state.db.as_ref().and_then(|db| db.lock().ok()) else {
        return Err("The database is unavailable.".to_string());
    };
    let project = |id: &str| {
        let thread = db.get_thread_json(id).ok().flatten();
        thread.map(|thread| thread["projectId"].clone())
    };
    let Some(source_project) = project(source_thread) else {
        return Err(format!("Thread '{source_thread}' does not exist."));
    };
    if find(&db, source_thread, plan_id).is_none() {
        return Err(format!(
            "Proposed plan '{plan_id}' does not exist on thread '{source_thread}'."
        ));
    }
    if project(thread_id) != Some(source_project) {
        return Err(format!(
            "Proposed plan '{plan_id}' belongs to thread '{source_thread}' in a different project."
        ));
    }
    Ok(Some(
        json!({ "threadId": source_thread, "planId": plan_id }),
    ))
}

/// Marks the plan a started turn implements.
pub(crate) fn mark_implemented(state: &AppState, thread_id: &str, turn_id: &str) {
    let found = {
        let Some(db) = state.db.as_ref().and_then(|db| db.lock().ok()) else {
            return;
        };
        let source = db.turn_source_plan(thread_id, turn_id).ok().flatten();
        source.and_then(|(thread, plan)| Some((find(&db, &thread, &plan)?, thread)))
    };
    let Some((mut plan, source_thread)) = found else {
        return;
    };
    if !plan["implementedAt"].is_null() {
        return;
    }
    let now = now_iso();
    plan["implementedAt"] = json!(now);
    plan["implementationThreadId"] = json!(thread_id);
    plan["updatedAt"] = json!(now);
    upsert(state, &source_thread, plan);
}
