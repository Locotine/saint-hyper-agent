//! The in-app browser of a desktop app that is connected to this server from another computer.
//!
//! A connected host has no desktop app of its own. The app that shows the host's chats
//! subscribes to `browserRelay.subscribe` over the connection it already has; a `browser_*` call
//! goes out on that stream, the app runs it in its browser, and `browserRelay.answer` brings the
//! result back. Nothing listens on the host, and the tools work only while the app is connected.
//! Each desktop serves, and can answer, only the chats it owns (`client_access.rs`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

use crate::rpc_ws::{encode_chunk, RpcError, RpcOutcome};

/// Time for the way there and back, on top of the tool's own limit.
const TRAVEL_TIME: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(crate) struct BrowserRelay {
    connections: AtomicU64,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The connected apps, newest last.
    apps: Vec<App>,
    waiting: HashMap<String, Waiting>,
}

struct App {
    connection: u64,
    client: Option<String>,
    events: mpsc::UnboundedSender<Value>,
}

struct Waiting {
    connection: u64,
    client: Option<String>,
    answer: oneshot::Sender<Result<Value, Value>>,
}

#[derive(Debug, PartialEq)]
pub(crate) enum RelayFailure {
    /// No desktop app of this client is connected.
    NoApp,
    /// The app went away before it answered.
    Disconnected,
    Timeout,
    /// The app's own error, as the contract shapes it.
    Reported(Value),
}

impl BrowserRelay {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Streams requests for `client`'s chats to its app until the stream is dropped.
    pub(crate) fn serve(
        self: &Arc<Self>,
        client: Option<String>,
        request_id: String,
        out: mpsc::Sender<String>,
    ) -> RpcOutcome {
        let (connection, mut requests) = self.connect(client);
        RpcOutcome::Stream(tokio::spawn(async move {
            let _connection = connection;
            while let Some(event) = requests.recv().await {
                if out.send(encode_chunk(&request_id, event)).await.is_err() {
                    break;
                }
            }
        }))
    }

    fn connect(
        self: &Arc<Self>,
        client: Option<String>,
    ) -> (Connection, mpsc::UnboundedReceiver<Value>) {
        let (events, requests) = mpsc::unbounded_channel();
        let id = self.connections.fetch_add(1, Ordering::Relaxed);
        self.state().apps.push(App {
            connection: id,
            client,
            events,
        });
        let relay = Arc::clone(self);
        (Connection { relay, id }, requests)
    }

    /// Runs `request` in the app of `client`. Dropping the future stops the tool there.
    pub(crate) async fn ask(
        self: &Arc<Self>,
        client: Option<&str>,
        mut request: Value,
        limit: Duration,
    ) -> Result<Value, RelayFailure> {
        let id = uuid::Uuid::new_v4().to_string();
        request["type"] = json!("request");
        request["requestId"] = json!(id);
        let (answer, answered) = oneshot::channel();
        let events = {
            let mut state = self.state();
            // The window that connected last is the one the user has open now.
            let app = state
                .apps
                .iter()
                .rev()
                .find(|app| app.client.as_deref() == client)
                .ok_or(RelayFailure::NoApp)?;
            let (connection, events) = (app.connection, app.events.clone());
            events.send(request).map_err(|_| RelayFailure::NoApp)?;
            let client = client.map(str::to_string);
            state.waiting.insert(
                id.clone(),
                Waiting {
                    connection,
                    client,
                    answer,
                },
            );
            events
        };
        let mut call = Call {
            relay: self,
            id,
            events: Some(events),
        };
        match tokio::time::timeout(limit + TRAVEL_TIME, answered).await {
            Ok(Ok(answer)) => {
                call.events = None;
                answer.map_err(RelayFailure::Reported)
            }
            Ok(Err(_)) => Err(RelayFailure::Disconnected),
            Err(_) => Err(RelayFailure::Timeout),
        }
    }

    /// `browserRelay.answer`: only the client that was asked may answer.
    pub(crate) fn answer(&self, client: Option<&str>, input: &Value) -> Result<Value, RpcError> {
        let id = input["requestId"].as_str().unwrap_or_default();
        let answer = match (input.get("result"), input.get("error")) {
            (Some(result), None) => Ok(result.clone()),
            (None, Some(error)) if error["code"].is_string() && error["message"].is_string() => {
                Err(error.clone())
            }
            _ => {
                return Err(RpcError::with_code(
                    "Send either a result or an error with a code and a message.",
                    "INVALID_INPUT",
                ))
            }
        };
        let mut state = self.state();
        let asked = state
            .waiting
            .get(id)
            .is_some_and(|waiting| waiting.client.as_deref() == client);
        // A tool that was stopped or timed out is no longer waited for.
        let accepted = asked
            && state
                .waiting
                .remove(id)
                .is_some_and(|waiting| waiting.answer.send(answer).is_ok());
        Ok(json!({ "accepted": accepted }))
    }
}

/// An app's subscription. When it ends, whoever waits for that app learns so at once.
struct Connection {
    relay: Arc<BrowserRelay>,
    id: u64,
}

impl Drop for Connection {
    fn drop(&mut self) {
        let mut state = self.relay.state();
        state.apps.retain(|app| app.connection != self.id);
        state
            .waiting
            .retain(|_, waiting| waiting.connection != self.id);
    }
}

struct Call<'a> {
    relay: &'a Arc<BrowserRelay>,
    id: String,
    /// Set until the app has answered: it is told to stop.
    events: Option<mpsc::UnboundedSender<Value>>,
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        self.relay.state().waiting.remove(&self.id);
        if let Some(events) = self.events.take() {
            let _ = events.send(json!({ "type": "cancel", "requestId": self.id }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: Duration = Duration::from_secs(5);

    #[tokio::test]
    async fn a_call_goes_to_the_client_that_owns_the_chat_and_only_it_can_answer() {
        let relay = Arc::new(BrowserRelay::default());
        let (_desk_a, mut to_a) = relay.connect(Some("desk-a".into()));
        let (_desk_b, mut to_b) = relay.connect(Some("desk-b".into()));
        let asking = {
            let relay = relay.clone();
            tokio::spawn(async move {
                relay
                    .ask(Some("desk-a"), json!({ "tool": "browser_tabs" }), LIMIT)
                    .await
            })
        };
        let request = to_a.recv().await.unwrap();
        assert_eq!(request["type"], "request");
        assert_eq!(request["tool"], "browser_tabs");
        assert!(to_b.try_recv().is_err());
        let answer = json!({ "requestId": request["requestId"], "result": { "tabs": [] } });
        let stranger = relay.answer(Some("desk-b"), &answer).unwrap();
        assert_eq!(stranger["accepted"], false);
        let owner = relay.answer(Some("desk-a"), &answer).unwrap();
        assert_eq!(owner["accepted"], true);
        assert_eq!(asking.await.unwrap(), Ok(json!({ "tabs": [] })));
        assert!(
            to_a.try_recv().is_err(),
            "an answered call is not cancelled"
        );
        let again = relay.answer(Some("desk-a"), &answer).unwrap();
        assert_eq!(again["accepted"], false);
    }

    #[tokio::test]
    async fn without_a_connected_app_the_call_fails_at_once() {
        let relay = Arc::new(BrowserRelay::default());
        let (_other, _requests) = relay.connect(Some("desk-b".into()));
        let failed = relay.ask(Some("desk-a"), json!({}), LIMIT).await;
        assert_eq!(failed, Err(RelayFailure::NoApp));
        assert_eq!(
            relay.ask(None, json!({}), LIMIT).await,
            Err(RelayFailure::NoApp)
        );
    }

    #[tokio::test]
    async fn an_app_that_disconnects_ends_its_calls() {
        let relay = Arc::new(BrowserRelay::default());
        let (desk, mut requests) = relay.connect(None);
        let ask = relay.ask(None, json!({}), LIMIT);
        let leave = async {
            requests.recv().await.unwrap();
            drop(desk);
        };
        let (failed, ()) = tokio::join!(ask, leave);
        assert_eq!(failed, Err(RelayFailure::Disconnected));
        assert!(relay.state().apps.is_empty() && relay.state().waiting.is_empty());
    }

    #[tokio::test]
    async fn a_stopped_call_is_cancelled_in_the_app() {
        let relay = Arc::new(BrowserRelay::default());
        let (_desk, mut requests) = relay.connect(None);
        let ask = relay.ask(None, json!({}), LIMIT);
        let short = Duration::from_millis(20);
        assert!(tokio::time::timeout(short, ask).await.is_err());
        let request = requests.recv().await.unwrap();
        let cancel = requests.recv().await.unwrap();
        assert_eq!(cancel["type"], "cancel");
        assert_eq!(cancel["requestId"], request["requestId"]);
        assert!(relay.state().waiting.is_empty());
    }

    #[test]
    fn an_answer_is_a_result_or_a_described_error() {
        let relay = BrowserRelay::default();
        for bad in [
            json!({ "requestId": "x" }),
            json!({ "requestId": "x", "error": { "code": "BrowserTimeout" } }),
            json!({ "requestId": "x", "result": {}, "error": { "code": "a", "message": "b" } }),
        ] {
            assert!(relay.answer(None, &bad).is_err(), "{bad}");
        }
    }
}
