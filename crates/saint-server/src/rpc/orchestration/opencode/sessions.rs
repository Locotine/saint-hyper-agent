//! What Saint does with a saved session outside of a turn: summarize it to free its context, and
//! read it to import it (TypeScript `compactThread` and `readExternalThread`). Each starts a
//! server of its own, as a turn does.

use std::{collections::HashSet, path::Path, time::Duration};

use reqwest::Method;
use serde_json::{json, Value};

use super::{
    server::{error_message, NoServer, Refused, Server},
    text, Account, NAME,
};
use crate::AppState;

/// A summary is an answer of the model, and a long conversation takes it a while.
pub(crate) const COMPACT_LIMIT: Duration = Duration::from_secs(5 * 60);
const PAGE: usize = 200;

/// One message of a saved session.
pub(crate) struct SavedMessage {
    pub id: String,
    pub by_user: bool,
    pub text: String,
    /// When it was sent, in milliseconds.
    pub at: Option<i64>,
}

/// Summarizes a session with a `provider/model`.
pub(crate) async fn compact(
    state: &AppState,
    account: &Account,
    directory: &str,
    session: &str,
    model: &str,
) -> Result<(), String> {
    let (provider, model) = model
        .split_once('/')
        .filter(|(provider, model)| !provider.is_empty() && !model.is_empty())
        .ok_or_else(|| {
            format!("{NAME} compaction requires a current 'provider/model' selection.")
        })?;
    let model = json!({ "providerID": provider, "modelID": model });
    let (server, _) = open(state, account, directory, session).await?;
    let compacted = server.compact(session, &model);
    let compacted = tokio::time::timeout(COMPACT_LIMIT, compacted).await;
    server.stop().await;
    match compacted {
        Ok(compacted) => compacted.map_err(|refused| refused.message),
        Err(_) => Err(format!("{NAME} did not finish compacting in time.")),
    }
}

/// The messages of a session that belongs to `directory`, oldest first.
pub(crate) async fn read(
    state: &AppState,
    account: &Account,
    directory: &str,
    session: &str,
) -> Result<Vec<SavedMessage>, String> {
    let (server, found) = open(state, account, directory, session).await?;
    let read = server.said(session).await;
    server.stop().await;
    let real = |path: &str| Path::new(path).canonicalize().ok();
    let home = text(&found["directory"]);
    if home.is_some_and(|home| home != directory && real(home) != real(directory)) {
        return Err(format!("This {NAME} session belongs to another folder."));
    }
    read.map_err(|refused| refused.message)
}

/// A server for the session, and what it says about the session.
async fn open(
    state: &AppState,
    account: &Account,
    directory: &str,
    session: &str,
) -> Result<(Server, Value), String> {
    if !super::is_session_id(session) {
        return Err(format!("{NAME} session id is not valid."));
    }
    let server = Server::open(state, account, directory, true).await;
    let server = server.map_err(|error| match error {
        NoServer::Unavailable(message) | NoServer::Failed(message) => message,
    })?;
    match server.session(session).await {
        Ok(found) => Ok((server, found)),
        Err(refused) => {
            server.stop().await;
            Err(refused.message)
        }
    }
}

impl super::server::Link {
    /// Version 1 answers when the summary is written, version 2 at once.
    async fn compact(&self, session: &str, model: &Value) -> Result<(), Refused> {
        let failed = |error: &Value| Refused {
            status: None,
            message: error_message(error)
                .unwrap_or("OpenCode could not compact the conversation.")
                .to_string(),
        };
        if !self.v2 {
            let path = format!("/session/{session}/summarize");
            self.finish(Method::POST, &path, Some(model)).await?;
            let last = self.messages(session, 1).await?.pop();
            let error = &last.unwrap_or_default()["info"]["error"];
            return if error.is_null() {
                Ok(())
            } else {
                Err(failed(error))
            };
        }
        let mut events = self.events().await?;
        let chosen = json!({ "providerID": model["providerID"], "id": model["modelID"] });
        let path = format!("/api/session/{session}");
        self.post(&format!("{path}/model"), &json!({ "model": chosen }))
            .await?;
        self.post(&format!("{path}/compact"), &json!({})).await?;
        while let Some(event) = events.next().await {
            let data = &event["data"];
            if data["sessionID"] != session {
                continue;
            }
            match event["type"].as_str() {
                Some("session.compaction.ended") => return Ok(()),
                Some("session.compaction.failed" | "session.execution.failed") => {
                    return Err(failed(&data["error"]))
                }
                _ => {}
            }
        }
        Err(failed(&Value::Null))
    }

    async fn said(&self, session: &str) -> Result<Vec<SavedMessage>, Refused> {
        if !self.v2 {
            let messages = self.get(&format!("/session/{session}/message")).await?;
            let messages = messages.as_array().into_iter().flatten();
            return Ok(messages
                .filter(|message| message["info"]["summary"] != true)
                .filter_map(|message| {
                    let info = &message["info"];
                    said(&info["role"], info, &message["parts"])
                })
                .collect());
        }
        let path = format!("/api/session/{session}/message?limit={PAGE}");
        let mut all = Vec::new();
        let mut seen = HashSet::new();
        let mut next = "order=asc".to_string();
        loop {
            let page = self.get(&format!("{path}&{next}")).await?;
            let messages = page["data"].as_array().into_iter().flatten();
            all.extend(messages.filter_map(|message| {
                let own = json!([{ "type": "text", "text": message["text"] }]);
                let parts = if message["type"] == "user" {
                    &own
                } else {
                    &message["content"]
                };
                said(&message["type"], message, parts)
            }));
            let Some(cursor) = text(&page["cursor"]["next"]) else {
                return Ok(all);
            };
            if !seen.insert(cursor.to_string()) {
                return Err(Refused {
                    status: None,
                    message: format!("{NAME} returned a repeated message cursor."),
                });
            }
            let cursor: String = form_urlencoded::byte_serialize(cursor.as_bytes()).collect();
            next = format!("cursor={cursor}");
        }
    }
}

/// A message of the user or the model that says something.
fn said(role: &Value, info: &Value, parts: &Value) -> Option<SavedMessage> {
    let by_user = match role.as_str()? {
        "user" => true,
        "assistant" => false,
        _ => return None,
    };
    // Synthetic parts are OpenCode's own words to the model.
    let parts = parts.as_array().into_iter().flatten();
    let parts = parts.filter(|part| part["type"] == "text" && part["synthetic"] != true);
    let texts: Vec<&str> = parts.filter_map(|part| part["text"].as_str()).collect();
    let text = texts.join("\n\n").trim().to_string();
    (!text.is_empty()).then(|| SavedMessage {
        id: info["id"].as_str().unwrap_or_default().to_string(),
        by_user,
        text,
        at: info["time"]["created"].as_i64(),
    })
}
