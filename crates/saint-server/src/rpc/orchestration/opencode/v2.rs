//! Version 2 of the OpenCode protocol in the shapes of version 1 (TypeScript
//! `openCodeV2Mapping.ts` and `openCodeV2Messages.ts`), so that a turn follows both the same way.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use super::text;

/// Version 1 names on the left. The first of two names for one thing is the way back.
const ACTIONS: [(&str, &str); 4] = [
    ("bash", "shell"),
    ("task", "subagent"),
    ("write", "edit"),
    ("patch", "edit"),
];

fn action(permission: &str) -> &str {
    let named = ACTIONS.iter().find(|(old, _)| *old == permission);
    named.map_or(permission, |(_, new)| new)
}

fn permission(action: &str) -> &str {
    match action {
        "shell" => "bash",
        "subagent" => "task",
        other => other,
    }
}

pub(super) fn rules(rules: &[Value]) -> Vec<Value> {
    let rules = rules.iter().map(|rule| {
        let name = rule["permission"].as_str().unwrap_or_default();
        json!({ "action": action(name), "resource": rule["pattern"], "effect": rule["action"] })
    });
    rules.collect()
}

pub(super) fn session(session: &Value) -> Value {
    let rules = session["permissions"].as_array().map(|rules| {
        let rules = rules.iter().map(|rule| {
            let name = rule["action"].as_str().unwrap_or_default();
            json!({ "permission": permission(name), "pattern": rule["resource"], "action": rule["effect"] })
        });
        rules.collect::<Vec<_>>()
    });
    json!({
        "id": session["id"], "parentID": session["parentID"], "permission": rules,
        "directory": session["location"]["directory"],
    })
}

pub(super) fn permission_request(asked: &Value) -> Value {
    let name = asked["action"].as_str().unwrap_or_default();
    json!({
        "id": asked["id"],
        "sessionID": asked["sessionID"],
        "permission": permission(name),
        "patterns": asked["resources"],
        "always": asked["save"],
    })
}

/// Fields that depend on others, or that a website fills in.
fn needs_own_interface(form: &Value) -> bool {
    let mut fields = form["fields"].as_array().into_iter().flatten();
    fields.any(|field| {
        let conditional = field["when"]
            .as_array()
            .is_some_and(|when| !when.is_empty());
        field["type"] == "external" || field["hidden"] == true || conditional
    })
}

/// A form as questions, which keep the form for the way back.
pub(super) fn questions(form: &Value) -> Value {
    let title = &form["title"];
    let questions = if needs_own_interface(form) {
        vec![json!({
            "header": title,
            "question": "This form needs OpenCode's interface. Complete it there, or cancel it here.",
            "options": [{ "label": "Cancel", "description": "Cancel this OpenCode form" }],
        })]
    } else {
        let fields = form["fields"].as_array().into_iter().flatten();
        let fields = fields.map(|field| {
            let own = text(&field["title"]);
            let question = text(&field["description"]).or(own);
            json!({
                "header": own.or(text(title)),
                "question": question.or(text(&field["key"])),
                "options": options(field),
                "multiple": field["type"] == "multiselect",
            })
        });
        fields.collect()
    };
    json!({ "id": form["id"], "sessionID": form["sessionID"], "questions": questions, "form": form })
}

fn options(field: &Value) -> Vec<Value> {
    if field["type"] == "boolean" {
        return vec![
            json!({ "label": "true", "description": "Yes" }),
            json!({ "label": "false", "description": "No" }),
        ];
    }
    let options = field["options"].as_array().into_iter().flatten();
    let options = options.map(|option| {
        let value = &option["value"];
        let or_value = |key: &str| text(&option[key]).map_or(value.clone(), |said| json!(said));
        json!({ "label": or_value("label"), "description": or_value("description") })
    });
    options.collect()
}

/// The values of a form from the answers to its questions. `Ok(None)` cancels the form.
pub(super) fn form_answer(form: &Value, answers: &[Vec<String>]) -> Result<Option<Value>, String> {
    if needs_own_interface(form) {
        return Ok(None);
    }
    let mut filled = Map::new();
    let fields = form["fields"].as_array().into_iter().flatten();
    for (index, field) in fields.enumerate() {
        let key = field["key"].as_str().unwrap_or_default();
        let given = answers.get(index).map(Vec::as_slice).unwrap_or_default();
        if given.is_empty() {
            if field["required"] == true {
                return Err(format!("OpenCode requires an answer for {key}."));
            }
            continue;
        }
        let value_of = |label: &String| {
            let mut options = field["options"].as_array().into_iter().flatten();
            let option = options.find(|option| {
                text(&option["label"]).or(text(&option["value"])) == Some(label.as_str())
            });
            let value = option.and_then(|option| option["value"].as_str());
            value.unwrap_or(label).to_string()
        };
        let values: Vec<String> = given.iter().map(value_of).collect();
        let first = values[0].as_str();
        let value = match field["type"].as_str().unwrap_or_default() {
            "multiselect" => Some(json!(values)),
            "boolean" => first.parse::<bool>().ok().map(Value::from),
            "integer" => first.parse::<i64>().ok().map(Value::from),
            "number" => {
                let number = first.parse::<f64>().ok().filter(|n| n.is_finite());
                number.map(Value::from)
            }
            _ => Some(json!(values.join(", "))),
        };
        let value = value.ok_or_else(|| format!("\"{first}\" is not a valid answer for {key}."))?;
        filled.insert(key.to_string(), value);
    }
    Ok(Some(Value::Object(filled)))
}

/// The providers with the models a turn can use. The settings of a provider or a variant may
/// hold credentials, so they stay out.
pub(super) fn providers(providers: &Value, models: &Value) -> Value {
    let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
    let models = list(models);
    let providers = list(providers).into_iter().map(|provider| {
        let own = models.iter().filter(|model| {
            model["providerID"] == provider["id"]
                && model["enabled"] == true
                && matches!(model["type"].as_str(), None | Some("chat"))
        });
        let own = own.filter_map(|model| {
            let variants = model["variants"].as_array().into_iter().flatten();
            let variants = variants.filter_map(|variant| Some((text(&variant["id"])?, json!({}))));
            let variants: Map<_, _> = variants.map(|(id, v)| (id.to_string(), v)).collect();
            let model_row = json!({
                "name": model["name"], "limit": model["limit"], "variants": variants,
                "cost": model["cost"], "status": model["status"],
            });
            Some((text(&model["id"])?.to_string(), model_row))
        });
        let own: Map<_, _> = own.collect();
        json!({ "id": provider["id"], "name": provider["name"], "models": own })
    });
    json!({ "providers": providers.collect::<Vec<_>>() })
}

pub(super) fn agents(agents: &Value) -> Value {
    let agents = agents.as_array().into_iter().flatten();
    let agents = agents.map(|agent| {
        let model = &agent["model"];
        json!({
            "name": agent["id"],
            "mode": agent["mode"],
            "hidden": agent["hidden"],
            "description": agent["description"],
            "model": { "providerID": model["providerID"], "modelID": model["id"] },
        })
    });
    agents.collect()
}

fn part_id(message: &str, kind: &str, ordinal: &Value) -> String {
    format!("{message}:{kind}:{ordinal}")
}

fn tool_part(session: &Value, message: &str, id: &str, name: &str, state: &Value) -> Value {
    let mut input = match &state["input"] {
        input @ Value::Object(_) => input.clone(),
        _ => json!({}),
    };
    let mut metadata = match &state["metadata"] {
        metadata @ Value::Object(_) => metadata.clone(),
        _ => json!({}),
    };
    if name == "subagent" {
        if let Some(agent) = text(&input["agent"]).map(str::to_string) {
            input["subagent_type"] = json!(agent);
        }
        if state["status"] == "completed" && metadata["status"] == "running" {
            metadata["background"] = json!(true);
        }
    }
    let mut shown = match state["status"].as_str().unwrap_or_default() {
        "streaming" => json!({ "status": "pending" }),
        "completed" => {
            let content = state["content"].as_array().into_iter().flatten();
            let said: Vec<&str> = content.filter_map(|item| item["text"].as_str()).collect();
            let title = text(&input["description"]).unwrap_or(name);
            json!({ "status": "completed", "title": title, "output": said.join("\n") })
        }
        "error" => json!({ "status": "error", "error": state["error"]["message"] }),
        _ => json!({ "status": "running" }),
    };
    shown["input"] = input;
    shown["metadata"] = metadata;
    json!({
        "id": format!("{message}:tool:{id}"),
        "sessionID": session,
        "messageID": message,
        "type": "tool",
        "callID": id,
        "tool": permission(name),
        "state": shown,
    })
}

/// A stored message, or `None` for the ones only OpenCode's interface shows.
pub(super) fn message(session: &str, message: &Value) -> Option<Value> {
    let id = text(&message["id"])?;
    let mut info = json!({ "id": id, "sessionID": session, "role": message["type"] });
    if message["type"] == "user" {
        return Some(json!({ "info": info, "parts": [] }));
    }
    if message["type"] != "assistant" {
        return None;
    }
    info["providerID"] = message["model"]["providerID"].clone();
    info["modelID"] = message["model"]["id"].clone();
    for key in ["finish", "cost", "tokens"] {
        info[key] = message[key].clone();
    }
    let session = json!(session);
    // Texts and reasoning are counted apart, while tools stand between them.
    let mut counted = HashMap::<&str, u64>::new();
    let content = message["content"].as_array().into_iter().flatten();
    let parts = content.filter_map(|part| match part["type"].as_str()? {
        "tool" => {
            let (tool, name) = (text(&part["id"])?, text(&part["name"])?);
            Some(tool_part(&session, id, tool, name, &part["state"]))
        }
        kind @ ("text" | "reasoning") => {
            let ordinal = counted.entry(kind).or_default();
            let part_id = part_id(id, kind, &json!(*ordinal));
            *ordinal += 1;
            Some(json!({
                "id": part_id, "sessionID": session, "messageID": id, "type": kind, "text": part["text"],
            }))
        }
        _ => None,
    });
    let parts: Vec<Value> = parts.collect();
    Some(json!({ "info": info, "parts": parts }))
}

/// Which sessions of a turn still have something to do. A subagent works in the background
/// while the session that called it rests, and wakes that session with its result.
#[derive(Default)]
pub(super) struct Work {
    running: HashSet<String>,
    /// Subagents whose result has not come back yet.
    awaited: HashSet<String>,
    /// What waits to be read by a session.
    inbox: HashSet<String>,
}

impl Work {
    pub fn is_done(&self) -> bool {
        self.running.is_empty() && self.awaited.is_empty() && self.inbox.is_empty()
    }

    /// A session was given something to read. The event that says so can come after the end of
    /// the step before.
    pub fn expects(&mut self, item: &str) {
        self.inbox.insert(item.to_string());
    }

    pub fn running(&self) -> impl Iterator<Item = &String> {
        self.running.iter()
    }

    /// Takes in an event of one of the turn's sessions, as OpenCode sent it.
    pub fn on_event(&mut self, event: &Value) {
        let data = &event["data"];
        let Some(session) = text(&data["sessionID"]) else {
            return;
        };
        let item = text(&data["inboxID"]).map(str::to_string);
        match event["type"].as_str().unwrap_or_default() {
            "session.execution.started" => {
                self.running.insert(session.to_string());
            }
            "session.execution.succeeded"
            | "session.execution.failed"
            | "session.execution.interrupted" => {
                self.running.remove(session);
            }
            "session.inbox.enqueued" => {
                let payload = &data["item"]["payload"]["metadata"];
                if let Some(child) = text(&payload["childID"]) {
                    self.awaited.remove(child);
                }
                self.inbox.extend(item);
            }
            "session.inbox.delivered" => {
                self.inbox.remove(&item.unwrap_or_default());
            }
            "session.tool.success" if data["metadata"]["status"] == "running" => {
                let child = text(&data["metadata"]["sessionID"]);
                self.awaited.extend(child.map(str::to_string));
            }
            _ => {}
        }
    }
}

/// Turns the events of version 2 into those of version 1. It keeps what the events of a tool
/// call leave out.
#[derive(Default)]
pub(super) struct Translator {
    models: HashMap<String, Value>,
    tools: HashMap<(String, String), (String, Value)>,
}

impl Translator {
    pub fn translate(&mut self, event: &Value) -> Vec<Value> {
        let data = &event["data"];
        let session = &data["sessionID"];
        let kind = event["type"].as_str().unwrap_or_default();
        let v1 =
            |kind: &str, properties: Value| vec![json!({ "type": kind, "properties": properties })];
        match kind {
            "permission.asked" => return v1(kind, permission_request(data)),
            "form.created" => return v1("question.asked", questions(&data["form"])),
            "permission.replied" => return v1(kind, data.clone()),
            "form.replied" | "form.cancelled" => {
                let answered = json!({ "sessionID": session, "requestID": data["id"] });
                return v1("question.replied", answered);
            }
            "session.created" => {
                let info = json!({ "id": session, "parentID": data["parentID"] });
                return v1(kind, json!({ "info": info }));
            }
            "session.retry.scheduled" => {
                let status = json!({
                    "type": "retry", "attempt": data["attempt"], "next": data["at"],
                    "message": data["error"]["message"],
                });
                let status = json!({ "sessionID": session, "status": status });
                return v1("session.status", status);
            }
            "session.compaction.ended" => {
                return v1("session.compacted", json!({ "sessionID": session }));
            }
            "session.compaction.failed" => {
                return v1(
                    "session.error",
                    json!({ "sessionID": session, "error": data["error"] }),
                );
            }
            _ => {}
        }
        let Some(message) = text(&data["assistantMessageID"]) else {
            return Vec::new();
        };
        let part_updated = |part: Value| {
            v1(
                "message.part.updated",
                json!({ "sessionID": session, "part": part }),
            )
        };
        match kind {
            "session.step.started" | "session.step.ended" | "session.step.failed" => {
                if kind == "session.step.started" {
                    self.models
                        .insert(message.to_string(), data["model"].clone());
                }
                let model = self.models.get(message).unwrap_or(&Value::Null);
                let mut info = json!({
                    "id": message, "sessionID": session, "role": "assistant",
                    "providerID": model["providerID"], "modelID": model["id"],
                });
                for key in ["finish", "tokens", "cost"] {
                    info[key] = data[key].clone();
                }
                if kind != "session.step.started" {
                    self.models.remove(message);
                }
                v1(
                    "message.updated",
                    json!({ "sessionID": session, "info": info }),
                )
            }
            "session.text.started"
            | "session.text.ended"
            | "session.reasoning.started"
            | "session.reasoning.ended" => {
                let kind = block(kind);
                part_updated(json!({
                    "id": part_id(message, kind, &data["ordinal"]), "sessionID": session,
                    "messageID": message, "type": kind, "text": data["text"],
                }))
            }
            "session.text.delta" | "session.reasoning.delta" => {
                let part = part_id(message, block(kind), &data["ordinal"]);
                v1(
                    "message.part.delta",
                    json!({
                        "sessionID": session, "messageID": message, "partID": part,
                        "field": "text", "delta": data["delta"],
                    }),
                )
            }
            _ => {
                let Some(id) = text(&data["id"]) else {
                    return Vec::new();
                };
                let call = (message.to_string(), id.to_string());
                let state = match kind {
                    "session.tool.input.started" => {
                        let name = data["name"].as_str().unwrap_or_default().to_string();
                        self.tools.insert(call.clone(), (name, json!({})));
                        json!({ "status": "streaming" })
                    }
                    "session.tool.called" => {
                        if let Some((_, input)) = self.tools.get_mut(&call) {
                            *input = data["input"].clone();
                        }
                        json!({ "status": "running" })
                    }
                    "session.tool.progress" => {
                        json!({ "status": "running", "metadata": data["metadata"] })
                    }
                    "session.tool.success" => json!({
                        "status": "completed", "content": data["content"], "metadata": data["metadata"],
                    }),
                    "session.tool.failed" => json!({
                        "status": "error", "error": data["error"], "metadata": data["metadata"],
                    }),
                    _ => return Vec::new(),
                };
                let Some((name, input)) = self.tools.get(&call) else {
                    return Vec::new();
                };
                let mut state = state;
                state["input"] = input.clone();
                let part = tool_part(session, message, id, name, &state);
                if matches!(kind, "session.tool.success" | "session.tool.failed") {
                    self.tools.remove(&call);
                }
                part_updated(part)
            }
        }
    }
}

fn block(event: &str) -> &'static str {
    if event.starts_with("session.reasoning.") {
        "reasoning"
    } else {
        "text"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_survive_the_way_there_and_back() {
        let old = super::super::rules::rules("approval-required", false, true);
        let mut old = old;
        old.push(json!({ "permission": "bash", "pattern": "ls *", "action": "allow" }));
        let new = rules(&old);
        assert_eq!(
            new[2],
            json!({ "action": "shell", "resource": "ls *", "effect": "allow" })
        );
        let kept = session(&json!({ "id": "s", "permissions": new }));
        assert_eq!(kept["permission"], json!(old));
        assert!(super::super::rules::in_force(&kept["permission"], &old));
    }

    #[test]
    fn a_form_takes_only_answers_that_fit() {
        let form = json!({ "id": "f", "sessionID": "s", "title": "Setup", "fields": [
            { "key": "color", "type": "string", "title": "Color", "required": true,
              "options": [{ "value": "r", "label": "Red" }] },
            { "key": "sure", "type": "boolean" },
            { "key": "count", "type": "integer" },
            { "key": "tags", "type": "multiselect", "options": [{ "value": "a" }, { "value": "b" }] },
        ] });
        let asked = questions(&form);
        assert_eq!(asked["questions"][0]["options"][0]["label"], "Red");
        assert_eq!(asked["questions"][1]["header"], "Setup");
        assert_eq!(asked["questions"][1]["question"], "sure");
        assert_eq!(asked["questions"][3]["multiple"], true);
        let given = |rows: &[&[&str]]| -> Vec<Vec<String>> {
            let row = |row: &&[&str]| row.iter().map(ToString::to_string).collect();
            rows.iter().map(row).collect()
        };
        let answer = form_answer(&form, &given(&[&["Red"], &["true"], &["3"], &["a", "c"]]));
        assert_eq!(
            answer.unwrap().unwrap(),
            json!({ "color": "r", "sure": true, "count": 3, "tags": ["a", "c"] })
        );
        assert!(form_answer(&form, &given(&[&[], &["true"]])).is_err());
        assert!(form_answer(&form, &given(&[&["Red"], &[], &["many"]])).is_err());

        let form = json!({ "title": "Sign in", "fields": [{ "key": "u", "type": "external" }] });
        assert_eq!(
            questions(&form)["questions"][0]["options"][0]["label"],
            "Cancel"
        );
        assert_eq!(form_answer(&form, &given(&[&["Cancel"]])), Ok(None));
    }

    #[test]
    fn events_and_the_stored_message_name_the_same_parts() {
        let mut translator = Translator::default();
        let mut parts = Vec::new();
        let mut feed = |kind: &str, data: Value| {
            let mut data = data;
            data["sessionID"] = json!("s");
            data["assistantMessageID"] = json!("m");
            let events = translator.translate(&json!({ "type": kind, "data": data }));
            parts.extend(events.into_iter().map(|e| e["properties"]["part"].clone()));
        };
        let content = json!([{ "type": "text", "text": "out" }]);
        feed("session.text.ended", json!({ "ordinal": 0, "text": "one" }));
        feed(
            "session.tool.input.started",
            json!({ "id": "c", "name": "shell" }),
        );
        feed(
            "session.tool.called",
            json!({ "id": "c", "input": { "command": "ls" } }),
        );
        feed(
            "session.tool.success",
            json!({ "id": "c", "content": content, "metadata": { "exit": 0 } }),
        );
        feed("session.text.ended", json!({ "ordinal": 1, "text": "two" }));
        // Without its start a call has no name.
        feed(
            "session.tool.success",
            json!({ "id": "c", "content": content }),
        );
        let stored = message(
            "s",
            &json!({ "id": "m", "type": "assistant", "content": [
            { "type": "text", "text": "one" },
            { "type": "tool", "id": "c", "name": "shell", "state": {
                "status": "completed", "input": { "command": "ls" }, "content": content,
                "metadata": { "exit": 0 } } },
            { "type": "text", "text": "two" },
        ] }),
        );
        assert_eq!(parts.len(), 5);
        assert_eq!(parts[2]["tool"], "bash");
        assert_eq!(
            stored.unwrap()["parts"],
            json!([parts[0], parts[3], parts[4]])
        );
        assert!(message("s", &json!({ "id": "m", "type": "idle" })).is_none());
    }
}
