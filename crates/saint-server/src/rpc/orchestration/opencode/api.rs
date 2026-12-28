//! What Saint asks of an OpenCode server, in either version of its protocol. Answers have the
//! shapes of version 1 (TypeScript `openCodeV2Client.ts`).

use std::{collections::HashSet, time::Duration};

use reqwest::Method;
use serde_json::{json, Value};

use super::{
    server::{Link, Refused},
    text, v2,
};

/// How long the first use of a folder may take to load its config.
const LOAD_LIMIT: Duration = Duration::from_secs(5);
const MCP_LIMIT: Duration = Duration::from_secs(9);
/// OpenCode reports a connected MCP server a little before its tools can be used.
const MCP_SETTLES: Duration = Duration::from_millis(200);

fn segment(name: &str) -> String {
    let encoded: String = form_urlencoded::byte_serialize(name.as_bytes()).collect();
    encoded.replace('+', "%20")
}

impl Link {
    async fn data(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, Refused> {
        let answer = self.call(method, path, body).await?;
        Ok(answer["data"].clone())
    }

    /// Waits until version 2 knows the models, agents and commands of the folder. It loads them
    /// at the first question and answers that one with nothing.
    pub async fn load(&self) -> Result<(), Refused> {
        if !self.v2 {
            return Ok(());
        }
        let mut events = self.events().await?;
        let known = self.data(Method::GET, "/api/command", None).await?;
        if known.as_array().is_some_and(|known| !known.is_empty()) {
            return Ok(());
        }
        let loaded = async {
            while let Some(event) = events.next().await {
                if event["type"] == "plugin.updated" {
                    return;
                }
            }
        };
        let _ = tokio::time::timeout(LOAD_LIMIT, loaded).await;
        Ok(())
    }

    /// `{ providers: [{ id, name, models }] }`
    pub async fn providers(&self) -> Result<Value, Refused> {
        if !self.v2 {
            return self.get("/config/providers").await;
        }
        let (models, providers) = tokio::join!(
            self.data(Method::GET, "/api/model", None),
            self.data(Method::GET, "/api/provider", None),
        );
        Ok(v2::providers(&providers?, &models?))
    }

    pub async fn agents(&self) -> Result<Value, Refused> {
        if !self.v2 {
            return self.get("/agent").await;
        }
        let agents = self.data(Method::GET, "/api/agent", None).await?;
        Ok(v2::agents(&agents))
    }

    pub async fn commands(&self) -> Result<Value, Refused> {
        if !self.v2 {
            return self.get("/command").await;
        }
        self.data(Method::GET, "/api/command", None).await
    }

    /// Adds an MCP server, or says why it does not work.
    pub async fn add_mcp(&self, name: &str, url: &str, token: &str) -> Result<(), String> {
        let mut config = json!({
            "type": "remote", "url": url, "oauth": false,
            "headers": { "Authorization": format!("Bearer {token}") },
        });
        let failed = |refused: Refused| refused.message;
        let check = |status: &Value| match status["status"].as_str() {
            Some("connected") => Ok(()),
            _ => Err(text(&status["error"])
                .unwrap_or("it did not connect")
                .to_string()),
        };
        if !self.v2 {
            config["enabled"] = json!(true);
            let wanted = json!({ "name": name, "config": config });
            let status = self.post("/mcp", &wanted).await.map_err(failed)?;
            return check(&status[name]);
        }
        let path = format!("/api/experimental/mcp/{}", segment(name));
        let wanted = json!({ "config": config });
        self.call(Method::PUT, &path, Some(&wanted))
            .await
            .map_err(failed)?;
        let connected = async {
            loop {
                let servers = self.data(Method::GET, "/api/mcp", None).await;
                let servers = servers.map_err(failed)?;
                let mut servers = servers.as_array().into_iter().flatten();
                let own = servers.find(|server| server["name"] == name);
                let status = own.map(|server| &server["status"]);
                if let Some(status) = status.filter(|status| status["status"] != "pending") {
                    check(status)?;
                    tokio::time::sleep(MCP_SETTLES).await;
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        let connected = tokio::time::timeout(MCP_LIMIT, connected).await;
        connected.unwrap_or_else(|_| Err("it did not connect in time".to_string()))
    }

    /// Returns `{ id }`.
    pub async fn create_session(&self, title: &str, rules: &[Value]) -> Result<Value, Refused> {
        if !self.v2 {
            let wanted = json!({ "title": title, "permission": rules });
            return self.post("/session", &wanted).await;
        }
        let wanted = json!({
            "title": title,
            "location": { "directory": self.directory },
            "permissions": v2::rules(rules),
        });
        self.data(Method::POST, "/api/session", Some(&wanted)).await
    }

    /// Returns `{ id, parentID, permission }`.
    pub async fn session(&self, id: &str) -> Result<Value, Refused> {
        if !self.v2 {
            return self.get(&format!("/session/{id}")).await;
        }
        let path = format!("/api/session/{id}");
        let session = self.data(Method::GET, &path, None).await?;
        Ok(v2::session(&session))
    }

    /// Adds rules to the ones a session has. Version 1 only ever adds, version 2 replaces.
    pub async fn add_rules(&self, id: &str, had: &[Value], new: &[Value]) -> Result<(), Refused> {
        let (path, wanted) = if self.v2 {
            let all = [had, new].concat();
            let wanted = json!({ "permissions": v2::rules(&all) });
            (format!("/api/session/{id}"), wanted)
        } else {
            (format!("/session/{id}"), json!({ "permission": new }))
        };
        let changed = self.call(Method::PATCH, &path, Some(&wanted)).await;
        changed.map(|_| ())
    }

    pub async fn last_message_id(&self, session: &str) -> Result<Option<String>, Refused> {
        let id = if self.v2 {
            let path = format!("/api/session/{session}/message?limit=1&order=desc");
            let last = self.data(Method::GET, &path, None).await?;
            last[0]["id"].clone()
        } else {
            let path = format!("/session/{session}/message?limit=1");
            let last = self.get(&path).await?;
            last[0]["info"]["id"].clone()
        };
        Ok(id.as_str().map(str::to_string))
    }

    /// The last messages of a session as `{ info, parts }`, oldest first.
    pub async fn messages(&self, session: &str, limit: usize) -> Result<Vec<Value>, Refused> {
        let mut messages = if self.v2 {
            let path = format!("/api/session/{session}/message?limit={limit}&order=desc");
            self.data(Method::GET, &path, None).await?
        } else {
            let path = format!("/session/{session}/message?limit={limit}");
            self.get(&path).await?
        };
        let messages = messages.as_array_mut().map(std::mem::take);
        let messages = messages.unwrap_or_default();
        if !self.v2 {
            return Ok(messages);
        }
        let messages = messages.iter().rev();
        Ok(messages
            .filter_map(|message| v2::message(session, message))
            .collect())
    }

    /// The sessions at work.
    pub async fn active(&self) -> Result<HashSet<String>, Refused> {
        let states = if self.v2 {
            self.data(Method::GET, "/api/session/active", None).await?
        } else {
            self.get("/session/status").await?
        };
        let states = states.as_object().into_iter().flatten();
        let active = states.filter(|(_, state)| state["type"] != "idle");
        Ok(active.map(|(id, _)| id.clone()).collect())
    }

    /// The open permission requests and the open questions.
    pub async fn requests(&self) -> Result<(Vec<Value>, Vec<Value>), Refused> {
        let list = |value: Value| value.as_array().cloned().unwrap_or_default();
        if !self.v2 {
            let permissions = self.get("/permission").await?;
            return Ok((list(permissions), list(self.get("/question").await?)));
        }
        let permissions = self.data(Method::GET, "/api/permission/request", None);
        let permissions = list(permissions.await?);
        let forms = list(self.data(Method::GET, "/api/form", None).await?);
        Ok((
            permissions.iter().map(v2::permission_request).collect(),
            forms.iter().map(v2::questions).collect(),
        ))
    }

    pub async fn reply_permission(&self, asked: &Value, reply: &str) -> Result<(), Refused> {
        let id = asked["id"].as_str().unwrap_or_default();
        let (path, body) = if self.v2 {
            let session = asked["sessionID"].as_str().unwrap_or_default();
            // `always` would count for the whole project, not only for this session.
            let reply = if reply == "always" { "once" } else { reply };
            (
                format!("/api/session/{session}/permission/{id}/reply"),
                json!({ "decision": reply }),
            )
        } else {
            (format!("/permission/{id}/reply"), json!({ "reply": reply }))
        };
        self.post(&path, &body).await.map(|_| ())
    }

    pub async fn reject_question(&self, asked: &Value) -> Result<(), Refused> {
        let id = asked["id"].as_str().unwrap_or_default();
        if !self.v2 {
            let path = format!("/question/{id}/reject");
            return self.post(&path, &json!({})).await.map(|_| ());
        }
        let session = asked["sessionID"].as_str().unwrap_or_default();
        let path = format!("/api/session/{session}/form/{id}");
        self.call(Method::DELETE, &path, None).await.map(|_| ())
    }

    /// Answers a question. Returns why the answers do not fit, in which case it is rejected.
    pub async fn answer_question(
        &self,
        asked: &Value,
        answers: &[Vec<String>],
    ) -> Result<Option<String>, Refused> {
        let id = asked["id"].as_str().unwrap_or_default();
        let (path, body) = if self.v2 {
            let (answer, problem) = match v2::form_answer(&asked["form"], answers) {
                Ok(answer) => (answer, None),
                Err(problem) => (None, Some(problem)),
            };
            let Some(answer) = answer else {
                self.reject_question(asked).await?;
                return Ok(problem);
            };
            let session = asked["sessionID"].as_str().unwrap_or_default();
            (
                format!("/api/session/{session}/form/{id}/reply"),
                json!({ "answer": answer }),
            )
        } else {
            (
                format!("/question/{id}/reply"),
                json!({ "answers": answers }),
            )
        };
        self.post(&path, &body).await?;
        Ok(None)
    }

    /// Starts a turn with a prompt in the shape of version 1.
    pub async fn prompt(&self, session: &str, prompt: &Value) -> Result<(), Refused> {
        if !self.v2 {
            let path = format!("/session/{session}/prompt_async");
            return self.post(&path, prompt).await.map(|_| ());
        }
        self.choose(session, prompt).await?;
        let parts = prompt["parts"].as_array().into_iter().flatten();
        let said: Vec<&str> = parts.filter_map(|part| part["text"].as_str()).collect();
        let wanted =
            json!({ "text": said.join("\n\n"), "files": files(prompt), "delivery": "steer" });
        let path = format!("/api/session/{session}/prompt");
        self.post(&path, &wanted).await.map(|_| ())
    }

    /// Says something to a session at work, which reads it at its next step. Version 2 only.
    /// Returns the id under which it waits for that.
    pub async fn steer(&self, session: &str, said: &str, files: &[Value]) -> Result<String, Refused> {
        let prompt = json!({ "parts": files });
        let wanted = json!({ "text": said, "files": self::files(&prompt), "delivery": "steer" });
        let path = format!("/api/session/{session}/prompt");
        let taken = self.data(Method::POST, &path, Some(&wanted)).await?;
        Ok(text(&taken["id"]).unwrap_or_default().to_string())
    }

    /// What waits for a session of version 2 to read it, as `{ id, text }`.
    pub async fn inbox(&self, session: &str) -> Result<Vec<(String, String)>, Refused> {
        let path = format!("/api/session/{session}/inbox");
        let items = self.data(Method::GET, &path, None).await?;
        let items = items.as_array().into_iter().flatten().filter_map(|entry| {
            let id = text(&entry["id"]).or(text(&entry["inboxID"]))?;
            // The entry is the item itself, or wraps it as the event does.
            let payload = [&entry["payload"], &entry["item"]["payload"]];
            let said = payload.into_iter().find_map(|payload| payload["text"].as_str());
            Some((id.to_string(), said?.to_string()))
        });
        Ok(items.collect())
    }

    /// Takes something back that a session of version 2 has not read.
    pub async fn take_back(&self, session: &str, id: &str) -> Result<(), Refused> {
        let path = format!("/api/session/{session}/inbox/{}", segment(id));
        self.call(Method::DELETE, &path, None).await.map(|_| ())
    }

    /// Runs one of OpenCode's commands. Version 1 answers when it is done, version 2 at once.
    pub async fn command(
        &self,
        session: &str,
        name: &str,
        arguments: &str,
        prompt: &Value,
    ) -> Result<(), Refused> {
        if self.v2 {
            self.choose(session, prompt).await?;
            let wanted = json!({
                "name": name, "text": arguments, "files": files(prompt), "delivery": "steer",
            });
            let path = format!("/api/session/{session}/command");
            return self.post(&path, &wanted).await.map(|_| ());
        }
        let parts = prompt["parts"].as_array().into_iter().flatten();
        let files: Vec<_> = parts.filter(|part| part["type"] == "file").collect();
        let mut wanted = json!({
            "command": name, "arguments": arguments, "agent": prompt["agent"], "parts": files,
        });
        let model = &prompt["model"];
        if let (Some(provider), Some(id)) = (text(&model["providerID"]), text(&model["modelID"])) {
            wanted["model"] = json!(format!("{provider}/{id}"));
        }
        if prompt["variant"].is_string() {
            wanted["variant"] = prompt["variant"].clone();
        }
        let path = format!("/session/{session}/command");
        self.finish(Method::POST, &path, Some(&wanted))
            .await
            .map(|_| ())
    }

    /// Version 2 keeps the agent and the model in the session.
    async fn choose(&self, session: &str, prompt: &Value) -> Result<(), Refused> {
        let agent = json!({ "agent": prompt["agent"] });
        self.post(&format!("/api/session/{session}/agent"), &agent)
            .await?;
        let model = &prompt["model"];
        if !model.is_object() {
            return Ok(());
        }
        let mut chosen = json!({ "providerID": model["providerID"], "id": model["modelID"] });
        if prompt["variant"].is_string() {
            chosen["variant"] = prompt["variant"].clone();
        }
        let path = format!("/api/session/{session}/model");
        self.post(&path, &json!({ "model": chosen }))
            .await
            .map(|_| ())
    }

    pub async fn abort(&self, session: &str) -> Result<(), Refused> {
        let path = if self.v2 {
            format!("/api/session/{session}/interrupt")
        } else {
            format!("/session/{session}/abort")
        };
        self.post(&path, &json!({})).await.map(|_| ())
    }

    pub fn is_v2(&self) -> bool {
        self.v2
    }
}

fn files(prompt: &Value) -> Vec<Value> {
    let parts = prompt["parts"].as_array().into_iter().flatten();
    let files = parts.filter(|part| part["type"] == "file");
    files
        .map(|file| json!({ "uri": file["url"], "name": file["filename"] }))
        .collect()
}
