//! Brings a snoozed thread back when its time comes (TypeScript `ThreadSnoozeReactor.ts`).

use std::{sync::Arc, time::Duration};

use chrono::{DateTime, Utc};
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;

use super::dispatch_command;
use crate::AppState;

/// The clock may be changed, or the machine sleep, so a far deadline is looked at again.
const RECHECK: Duration = Duration::from_secs(60);
const RETRY: Duration = Duration::from_secs(5);

/// Wakes the threads that are due and says when to look again.
async fn wake_due(state: &Arc<AppState>) -> Duration {
    let snoozed = {
        let db = state.db.as_ref().and_then(|db| db.lock().ok());
        db.map(|db| db.snoozed_threads())
    };
    let snoozed = match snoozed {
        Some(Ok(snoozed)) => snoozed,
        Some(Err(error)) => {
            tracing::warn!(%error, "Could not read the snoozed threads");
            return RETRY;
        }
        None => return RETRY,
    };
    let mut wait = RECHECK;
    for (thread_id, until) in snoozed {
        let Ok(due) = DateTime::parse_from_rfc3339(&until) else {
            continue;
        };
        if let Ok(left) = (due.with_timezone(&Utc) - Utc::now()).to_std() {
            wait = wait.min(left.max(Duration::from_millis(1)));
            continue;
        }
        let command = json!({
            "type": "thread.meta.update",
            "commandId": format!("server:thread-snooze:{}", uuid::Uuid::new_v4()),
            "threadId": thread_id,
            "snoozedUntil": null,
            // Refused when the user chose another time meanwhile.
            "expectedSnoozedUntil": until,
        });
        if let Err(error) = dispatch_command(state.clone(), command).await {
            tracing::warn!(thread_id, error = %error.message, "Could not end a thread's snooze");
            wait = wait.min(RETRY);
        }
    }
    wait
}

/// Runs until the event bus closes.
pub fn spawn_thread_snooze_reactor(state: AppState) {
    let state = Arc::new(state);
    tokio::spawn(async move {
        let mut events = state.events.orchestration.subscribe();
        loop {
            let deadline = tokio::time::Instant::now() + wake_due(&state).await;
            loop {
                tokio::select! {
                    _ = tokio::time::sleep_until(deadline) => break,
                    event = events.recv() => match event {
                        Ok(event) if event["type"] == "thread.meta-updated"
                            && event["payload"]["snoozedUntil"].is_string() => break,
                        Ok(_) => {}
                        Err(RecvError::Lagged(_)) => break,
                        Err(RecvError::Closed) => return,
                    },
                }
            }
        }
    });
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::claude_live::tests::{fixture, Fixture, THREAD};
    use super::*;

    async fn snooze(f: &Fixture, until: &str) {
        let command = json!({
            "type": "thread.meta.update", "commandId": uuid::Uuid::new_v4().to_string(),
            "threadId": THREAD, "snoozedUntil": until,
        });
        dispatch_command(f.state.clone(), command).await.unwrap();
    }

    fn snoozed(f: &Fixture) -> (bool, bool) {
        let db = f.state.db.as_ref().unwrap().lock().unwrap();
        let shell = db.get_thread_shell_json(THREAD).unwrap().unwrap();
        (
            shell["snoozedUntil"].is_string(),
            shell["snoozeReminderAt"].is_string(),
        )
    }

    #[tokio::test]
    async fn a_thread_comes_back_when_its_time_comes() {
        let f = fixture();
        snooze(&f, "2999-01-01T00:00:00.000Z").await;
        assert_eq!(wake_due(&f.state).await, RECHECK);
        assert_eq!(snoozed(&f), (true, false));

        // The reactor hears of a nearer time while it waits.
        spawn_thread_snooze_reactor((*f.state).clone());
        tokio::time::sleep(Duration::from_millis(20)).await;
        let soon = Utc::now() + chrono::Duration::milliseconds(150);
        snooze(&f, &soon.to_rfc3339()).await;
        assert_eq!(snoozed(&f), (true, false));
        f.wait("the reminder", |f| snoozed(f) == (false, true))
            .await;
    }
}
