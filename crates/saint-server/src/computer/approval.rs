//! Asking the user before an agent changes anything on the desktop (TypeScript
//! `ComputerApprovalGate`). One answer holds for the turn; a decline is not asked about again.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{json, Value};
use uuid::Uuid;

use super::ActionError;
use crate::agent_gateway::GatewayCaller;
use crate::rpc::orchestration::emit_activity;
use crate::AppState;

const EXPIRES_AFTER: Duration = Duration::from_secs(5 * 60);
const MAX_WAITING_PER_THREAD: usize = 8;
const MAX_WAITING: usize = 128;
const REQUEST_TYPE: &str = "tool";

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Answer {
    Accepted,
    Declined,
    /// The card closed before the user answered.
    Cancelled,
}

/// What one answer allows until the turn ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Scope {
    /// Routine actions, which leave the person's pointer and keyboard alone.
    Task,
    /// The person's own pointer and keyboard.
    RealInput,
}

struct TurnConsent {
    turn_id: String,
    granted: Mutex<Option<bool>>,
    /// Held while the user is asked, so calls that come meanwhile share the answer.
    asking: tokio::sync::Mutex<()>,
    asked: AtomicU64,
}

pub(super) struct Approvals {
    /// By thread and scope.
    turns: Mutex<HashMap<(String, Scope), Arc<TurnConsent>>>,

    /// Open cards by thread.
    waiting: Mutex<HashMap<String, usize>>,
    expires_after: Duration,
}

impl Default for Approvals {
    fn default() -> Self {
        Self {
            turns: Mutex::default(),
            waiting: Mutex::default(),
            expires_after: EXPIRES_AFTER,
        }
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Approvals {
    fn consent(&self, thread_id: &str, turn_id: &str, scope: Scope) -> Arc<TurnConsent> {
        let mut turns = locked(&self.turns);
        let key = (thread_id.to_string(), scope);
        let current = turns.get(&key).filter(|c| c.turn_id == turn_id);
        if let Some(consent) = current {
            return consent.clone();
        }
        let consent = Arc::new(TurnConsent {
            turn_id: turn_id.to_string(),
            granted: Mutex::default(),
            asking: tokio::sync::Mutex::default(),
            asked: AtomicU64::new(0),
        });
        turns.insert(key, consent.clone());
        consent
    }

    fn still_holds(&self, consent: &Arc<TurnConsent>) -> bool {
        let turns = locked(&self.turns);
        let mut current = turns.values();
        current.any(|c| Arc::ptr_eq(c, consent))
    }

    pub fn forget(&self, thread_id: &str) {
        locked(&self.turns).retain(|(thread, _), _| thread != thread_id);
    }

    /// Someone took the desktop over, so no earlier yes counts any more.
    pub fn forget_all(&self) {
        locked(&self.turns).clear();
    }

    /// The answer for the whole turn, asked for once.
    pub async fn for_turn(
        &self,
        state: &AppState,
        caller: &GatewayCaller,
        turn_id: &str,
        tool: &str,
        args: &Value,
        scope: Scope,
    ) -> Result<Answer, ActionError> {
        let consent = self.consent(&caller.thread_id, turn_id, scope);
        let decided = || {
            let granted = *locked(&consent.granted);
            granted.map(|yes| {
                if yes {
                    Answer::Accepted
                } else {
                    Answer::Declined
                }
            })
        };
        let asked_before = consent.asked.load(Ordering::SeqCst);
        if let Some(answer) = decided() {
            return Ok(answer);
        }
        let _asking = consent.asking.lock().await;
        if let Some(answer) = decided() {
            return Ok(answer);
        }
        if consent.asked.load(Ordering::SeqCst) != asked_before {
            // The card this call waited for closed without an answer.
            return Ok(Answer::Cancelled);
        }
        let answer = self
            .ask(state, &caller.thread_id, turn_id, tool, args, Some(scope))
            .await;
        consent.asked.fetch_add(1, Ordering::SeqCst);
        let answer = answer?;
        if !self.still_holds(&consent) {
            return Ok(Answer::Cancelled);
        }
        if answer != Answer::Cancelled {
            *locked(&consent.granted) = Some(answer == Answer::Accepted);
        }
        Ok(answer)
    }

    /// Shows one card and waits for its answer.
    pub async fn ask(
        &self,
        state: &AppState,
        thread_id: &str,
        turn_id: &str,
        tool: &str,
        args: &Value,
        scope: Option<Scope>,
    ) -> Result<Answer, ActionError> {
        let _place = self.take_place(thread_id)?;
        let request_id = format!("computer:{}", Uuid::new_v4());
        let runtime = &state.turn_runtime;
        let answer = runtime
            .register_pending_approval(state, thread_id, turn_id, &request_id, REQUEST_TYPE)
            .await;
        let Some(answer) = answer else {
            return Ok(Answer::Cancelled);
        };
        let publish = |kind: &str, summary: &str, decision: Option<&str>| {
            let mut payload = json!({
                "requestId": request_id,
                "requestKind": REQUEST_TYPE,
                "requestType": REQUEST_TYPE,
                "toolName": tool,
                "toolParamsDisplay": super::audit::display_args(args),
                "sessionApprovalAvailable": false,
            });
            if let Some(scope) = scope {
                payload["approvalScope"] = json!(match scope {
                    Scope::Task => "computer-task",
                    Scope::RealInput => "computer-foreground",
                });
            }
            if let Some(decision) = decision {
                payload["decision"] = json!(decision);
            }
            emit_activity(state, thread_id, turn_id, "info", kind, summary, payload);
        };
        let summary = match scope {
            Some(Scope::Task) => "Allow Computer for this task",
            Some(Scope::RealInput) => "Allow Computer to use your pointer and keyboard",
            None => "Computer action needs approval",
        };
        publish("approval.requested", summary, None);
        let mut card = OpenCard {
            state,
            thread_id,
            request_id: &request_id,
            open: true,
        };
        let decision = tokio::time::timeout(self.expires_after, answer).await;
        card.open = false;
        let Ok(decision) = decision else {
            runtime
                .withdraw_pending(state, thread_id, &request_id)
                .await;
            return Err(ActionError::not_sent(
                "approval_expired",
                "The computer approval expired without an answer; no input was sent. Request approval again only if the action is still needed.",
            ));
        };
        let decision = decision.unwrap_or_else(|_| "cancel".to_string());
        // A card that closed with its turn was already settled there.
        let settled = crate::provider_runtime::settle_response(
            state,
            thread_id,
            turn_id,
            "approval",
            Some(&request_id),
            Ok(()),
        );
        if settled.is_ok() {
            let summary = "Computer approval resolved";
            publish("approval.resolved", summary, Some(&decision));
        }
        Ok(match decision.as_str() {
            "accept" => Answer::Accepted,
            "cancel" => Answer::Cancelled,
            // A yes for the whole session is not on offer here.
            _ => Answer::Declined,
        })
    }

    fn take_place(&self, thread_id: &str) -> Result<Place<'_>, ActionError> {
        let mut waiting = locked(&self.waiting);
        let full = if waiting.get(thread_id).copied().unwrap_or(0) >= MAX_WAITING_PER_THREAD {
            "Too many computer approvals are waiting for this chat; try again once an earlier prompt settles."
        } else if waiting.values().sum::<usize>() >= MAX_WAITING {
            "Too many computer approvals are waiting."
        } else {
            *waiting.entry(thread_id.to_string()).or_default() += 1;
            return Ok(Place {
                approvals: self,
                thread_id: thread_id.to_string(),
            });
        };
        Err(ActionError::not_sent("approval_queue_full", full))
    }
}

struct Place<'a> {
    approvals: &'a Approvals,
    thread_id: String,
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        let mut waiting = locked(&self.approvals.waiting);
        if let Some(count) = waiting.get_mut(&self.thread_id) {
            *count -= 1;
            if *count == 0 {
                waiting.remove(&self.thread_id);
            }
        }
    }
}

/// Closes the card when the agent hangs up while the user is still asked.
struct OpenCard<'a> {
    state: &'a AppState,
    thread_id: &'a str,
    request_id: &'a str,
    open: bool,
}

impl Drop for OpenCard<'_> {
    fn drop(&mut self) {
        if !self.open {
            return;
        }
        let state = self.state.clone();
        let (thread_id, request_id) = (self.thread_id.to_string(), self.request_id.to_string());
        tokio::spawn(async move {
            let runtime = state.turn_runtime.clone();
            runtime
                .withdraw_pending(&state, &thread_id, &request_id)
                .await;
        });
    }
}
