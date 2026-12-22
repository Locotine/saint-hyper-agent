//! Questions an ACP agent puts to the user, as the question card's fields, and the answers in
//! the form the agent asked for (TypeScript `AcpElicitationSupport.ts`). The user's answers arrive as `{ id: { answers: [..] } }`.

use serde_json::{json, Map, Value};

use super::text;

fn choice(label: &str, description: Option<&str>) -> Value {
    json!({ "label": label, "description": description.unwrap_or(label) })
}

fn values(answers: &Value, id: &str) -> Vec<String> {
    let given = answers[id]["answers"].as_array();
    let given = given.into_iter().flatten().filter_map(text);
    given.map(str::to_string).collect()
}

fn property_options(property: &Value) -> Vec<Value> {
    let named = |list: &Value| -> Option<Vec<Value>> {
        let options = list.as_array()?.iter();
        let options = options
            .filter_map(|option| Some(choice(text(&option["const"])?, text(&option["title"]))));
        Some(options.collect())
    };
    let plain = |list: &Value| -> Option<Vec<Value>> {
        let options = list.as_array()?.iter().filter_map(Value::as_str);
        Some(options.map(|value| choice(value, None)).collect())
    };
    let found = match property["type"].as_str() {
        Some("string") => named(&property["oneOf"]).or_else(|| plain(&property["enum"])),
        Some("array") => {
            let items = &property["items"];
            plain(&items["enum"]).or_else(|| named(&items["anyOf"]))
        }
        Some("boolean") => Some(vec![choice("Yes", None), choice("No", None)]),
        _ => None,
    };
    found.unwrap_or_default()
}

fn has_option(options: &[Value], label: &str) -> bool {
    options.iter().any(|option| option["label"] == label)
}

/// The free-text field that goes with a choice in Antigravity's forms: `x_other` beside `x`. The
/// card has one "Other" entry for both.
fn other_field(fields: &Map<String, Value>, id: &str) -> Option<String> {
    let other = format!("{id}_other");
    let field = fields.get(&other)?;
    (field["type"] == "string" && property_options(field).is_empty()).then_some(other)
}

/// The answer when the user gives none.
pub(super) fn declined() -> Value {
    json!({ "action": "decline" })
}

/// An elicitation form. `None` for a URL prompt or a form without fields, which no card shows.
pub(super) fn form(params: &Value) -> Option<Value> {
    let fields = params["requestedSchema"]["properties"].as_object()?;
    if params["mode"] != "form" {
        return None;
    }
    let others: Vec<String> = fields
        .keys()
        .filter_map(|id| other_field(fields, id))
        .collect();
    let mut shown: Vec<_> = fields
        .iter()
        .filter(|(id, _)| !others.contains(id))
        .collect();
    // Parsed objects lose the order of their fields; `required` usually still has it.
    let required = params["requestedSchema"]["required"].as_array();
    let place = |id: &String| required?.iter().position(|name| name == id);
    shown.sort_by_key(|(id, _)| place(id).unwrap_or(usize::MAX));
    let questions: Vec<Value> = shown
        .into_iter()
        .enumerate()
        .map(|(index, (id, field))| {
            let mut options = property_options(field);
            if other_field(fields, id).is_some() {
                options.retain(|option| option["label"] != "other");
            }
            let header = text(&field["title"]).map(str::to_string);
            json!({
                "id": id,
                "header": header.unwrap_or_else(|| format!("Question {}", index + 1)),
                "question": text(&field["description"])
                    .or_else(|| text(&params["message"])).unwrap_or("Question"),
                "options": options,
                "multiSelect": field["type"] == "array",
            })
        })
        .collect();
    (!questions.is_empty()).then_some(Value::Array(questions))
}

/// One answer in the type its field asks for.
fn typed(field: &Value, given: &[String]) -> Option<Value> {
    let first = given.first()?;
    match field["type"].as_str() {
        Some("array") => Some(json!(given)),
        Some("boolean") => match first.to_lowercase().as_str() {
            "true" | "yes" | "1" | "on" => Some(json!(true)),
            "false" | "no" | "0" | "off" => Some(json!(false)),
            _ => None,
        },
        Some("integer") => first.parse::<i64>().ok().map(|number| json!(number)),
        Some("number") => {
            let number = first
                .parse::<f64>()
                .ok()
                .filter(|number| number.is_finite());
            number.map(|number| json!(number))
        }
        _ => Some(json!(first)),
    }
}

pub(super) fn form_reply(params: &Value, answers: &Value) -> Value {
    let empty = Map::new();
    let fields = params["requestedSchema"]["properties"].as_object();
    let fields = fields.unwrap_or(&empty);
    let mut content = Map::new();
    for (id, field) in fields {
        let given = values(answers, id);
        let Some(other) = other_field(fields, id) else {
            if let Some(value) = typed(field, &given) {
                content.insert(id.clone(), value);
            }
            continue;
        };
        let options = property_options(field);
        let (picked, own): (Vec<String>, Vec<String>) = given
            .into_iter()
            .partition(|value| has_option(&options, value));
        if !own.is_empty() {
            content.insert(other, json!(own.join("\n")));
        }
        if field["type"] == "array" {
            content.insert(id.clone(), json!(picked));
        } else if let Some(first) = picked.first() {
            content.insert(id.clone(), json!(first));
        }
    }
    json!({ "action": "accept", "content": content })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forms_keep_the_type_of_each_field() {
        let params = json!({ "mode": "form", "message": "Set up?", "requestedSchema": {
            "properties": {
                "count": { "type": "integer", "title": "Count" },
                "lang": { "type": "string", "enum": ["rust", "other"] },
                "lang_other": { "type": "string" },
                "tests": { "type": "boolean", "description": "Write tests?" },
            } } });
        let questions = form(&params).unwrap();
        assert_eq!(questions.as_array().unwrap().len(), 3);
        let find = |id: &str| {
            let all = questions.as_array().unwrap().iter();
            all.clone()
                .find(|question| question["id"] == id)
                .unwrap()
                .clone()
        };
        assert_eq!(find("lang")["options"], json!([choice("rust", None)]));
        assert_eq!(find("tests")["question"], "Write tests?");
        let answers = json!({ "count": { "answers": ["3"] }, "lang": { "answers": ["go"] },
            "tests": { "answers": ["Yes"] } });
        assert_eq!(
            form_reply(&params, &answers)["content"],
            json!({ "count": 3, "lang_other": "go", "tests": true })
        );
        assert!(form(&json!({ "mode": "url", "url": "https://x" })).is_none());
    }
}
