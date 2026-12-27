//! What Saint's modes mean to OpenCode, and how its requests look to the user (TypeScript
//! `buildOpenCodePermissionRules` and the mapping helpers of `OpenCodeAdapter.ts`).

use serde_json::{json, Value};

use super::{super::user_requests, text, NAME};

/// What a planning turn may use. Everything else is refused, tools of MCP servers too.
const PLANNING_TOOLS: [&str; 11] = [
    "read",
    "glob",
    "grep",
    "list",
    "lsp",
    "webfetch",
    "websearch",
    "codesearch",
    "todoread",
    "todowrite",
    "question",
];

const PLAN_PREFIX: &str = "Saint plan mode is active.\nDo not implement or mutate files in this turn. You may inspect or ask targeted questions as needed.\nWhen you are ready to present the final plan, wrap only the final plan markdown in these exact tags:\n<proposed_plan>\nplan content\n</proposed_plan>\nUse at most one proposed_plan block. Keep the tags in English exactly as shown.";

fn rule(permission: &str, action: &str) -> Value {
    json!({ "permission": permission, "pattern": "*", "action": action })
}

/// The rules of a session; the last one that fits a call decides. The first one fits all, so
/// earlier rules of the session stop counting.
pub(super) fn rules(runtime_mode: &str, plan_mode: bool, reaches_subagents: bool) -> Vec<Value> {
    if plan_mode {
        let allowed = PLANNING_TOOLS.map(|tool| rule(tool, "allow"));
        return std::iter::once(rule("*", "deny")).chain(allowed).collect();
    }
    if runtime_mode == "full-access" {
        return vec![rule("*", "allow")];
    }
    let mut rules = vec![rule("*", "ask"), rule("question", "allow")];
    if !reaches_subagents {
        // Subagents of version 1 do not get these rules, and only Saint's own server can be
        // told to ask.
        rules.push(rule("task", "deny"));
    }
    rules
}

/// Whether the session already follows the rules, apart from what the user allowed since.
pub(super) fn in_force(session: &Value, rules: &[Value]) -> bool {
    let Some(kept) = session.as_array() else {
        return false;
    };
    let base = kept
        .iter()
        .rposition(|rule| rule["permission"] == "*" && rule["pattern"] == "*");
    base.is_some_and(|base| kept[base..].starts_with(rules))
}

pub(super) fn request_type(permission: &str) -> &'static str {
    match permission {
        "bash" => "command_execution_approval",
        "read" => "file_read_approval",
        "edit" => "file_change_approval",
        _ => "tool_approval",
    }
}

/// The name of a gateway tool of Saint in a permission, which puts `saint_` before it.
pub(super) fn saint_tool(permission: &str) -> Option<&str> {
    permission.strip_prefix("saint_")
}

fn question_id(index: usize, question: &Value) -> String {
    let header = question["header"].as_str().unwrap_or_default();
    let mut slug = String::new();
    for c in header.trim().to_lowercase().chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            slug.push(c);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    if slug.is_empty() {
        format!("question-{index}")
    } else {
        format!("question-{index}-{slug}")
    }
}

/// The questions as the question card shows them. `None` when one of them cannot be shown.
pub(super) fn questions(asked: &Value) -> Option<Value> {
    let asked = asked["questions"].as_array()?;
    let named: Vec<Value> = asked
        .iter()
        .enumerate()
        .map(|(index, question)| {
            let unnamed = format!("Question {}", index + 1);
            json!({
                "id": question_id(index, question),
                "header": text(&question["header"]).unwrap_or(&unnamed),
                "question": question["question"],
                "options": question["options"],
                "multiSelect": question["multiple"] == true,
            })
        })
        .collect();
    let shown = crate::provider_requests::codex_questions(&json!({ "questions": named }))?;
    (shown.as_array()?.len() == asked.len()).then_some(shown)
}

/// The answers in the order of the questions, or `None` when the user gave none.
pub(super) fn question_answers(asked: &Value, answers: &Value) -> Option<Vec<Vec<String>>> {
    if !user_requests::answered_any(answers) {
        return None;
    }
    let questions = asked["questions"].as_array()?.iter().enumerate();
    let given = questions
        .map(|(index, question)| user_requests::values(answers, &question_id(index, question)));
    Some(given.collect())
}

pub(super) fn plan_prompt(prompt: &str) -> String {
    if prompt.is_empty() {
        return PLAN_PREFIX.to_string();
    }
    format!("{PLAN_PREFIX}\n\nUser request:\n{prompt}")
}

/// The plan in what a planning turn said: the marked part, or all of it.
pub(super) fn plan(said: &str) -> Option<&str> {
    let marked = said
        .split_once("<proposed_plan>")
        .and_then(|(_, rest)| rest.split_once("</proposed_plan>"))
        .map(|(plan, _)| plan.trim())
        .filter(|plan| !plan.is_empty());
    marked.or(Some(said.trim()).filter(|said| !said.is_empty()))
}

/// The model as OpenCode names it, or `None` for its own default.
pub(super) fn model(chosen: Option<&str>) -> Result<Option<Value>, String> {
    let chosen = chosen.map(str::trim).unwrap_or_default();
    if matches!(chosen, "" | "default" | "auto") {
        return Ok(None);
    }
    match chosen.split_once('/') {
        Some((provider, id)) if !provider.is_empty() && !id.is_empty() => {
            Ok(Some(json!({ "providerID": provider, "modelID": id })))
        }
        _ => Err(format!(
            "{NAME} model selection must use the 'provider/model' format, not \"{chosen}\"."
        )),
    }
}

/// The context window of a model in the answer of `/config/providers`.
pub(super) fn context_limit(configured: &Value, provider: &str, model: &str) -> Option<u64> {
    let providers = configured["providers"].as_array()?;
    let provider = providers.iter().find(|entry| entry["id"] == provider)?;
    let limit = provider["models"][model]["limit"]["context"].as_u64()?;
    (limit > 0).then_some(limit)
}

/// OpenCode's config with a smaller context window for `model`. `None` when that changes nothing
/// or the user's config cannot be read, which OpenCode then reports itself.
pub(super) fn with_window(
    config: Option<&str>,
    model: &str,
    limits: &Value,
    window: u64,
) -> Option<String> {
    let (provider, id) = model.split_once('/')?;
    if limits["context"].as_u64()? <= window {
        return None;
    }
    let mut limits = limits.clone();
    limits["context"] = json!(window);
    for key in ["input", "output"] {
        if let Some(limit) = limits[key].as_u64() {
            limits[key] = json!(limit.min(window));
        }
    }
    let config = config.map(str::trim).filter(|config| !config.is_empty());
    let mut config: Value = serde_json::from_str(config.unwrap_or("{}")).ok()?;
    let mut at = &mut config;
    for key in ["provider", provider, "models", id] {
        at = at.as_object_mut()?.entry(key).or_insert_with(|| json!({}));
    }
    at.as_object_mut()?.insert("limit".to_string(), limits);
    Some(config.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_smaller_window_joins_the_users_config() {
        let limits = json!({ "context": 1_000_000, "input": 900_000, "output": 131_072 });
        let own = r#"{"theme":"x","provider":{"p":{"options":{"a":1}}}}"#;
        let config = with_window(Some(own), "p/m/x", &limits, 200_000).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&config).unwrap(),
            json!({ "theme": "x", "provider": { "p": { "options": { "a": 1 }, "models": { "m/x": {
                "limit": { "context": 200_000, "input": 200_000, "output": 131_072 },
            } } } } })
        );
        assert!(with_window(None, "p/m", &limits, 1_000_000).is_none());
        assert!(with_window(None, "p/m", &Value::Null, 200_000).is_none());
        assert!(with_window(Some("{ // comment"), "p/m", &limits, 200_000).is_none());
    }

    #[test]
    fn rules_stay_until_the_mode_changes() {
        let ask = rules("approval-required", false, true);
        let mut kept = rules("full-access", false, true);
        assert!(in_force(&json!(kept), &rules("full-access", false, true)));
        assert!(!in_force(&json!(kept), &ask));
        kept.extend(ask.clone());
        kept.push(json!({ "permission": "bash", "pattern": "echo *", "action": "allow" }));
        assert!(in_force(&json!(kept), &ask));
        kept.extend(rules("auto", true, true));
        assert!(!in_force(&json!(kept), &ask));
        assert!(!in_force(&Value::Null, &ask));
        let external = rules("auto", false, false);
        assert_eq!(external.last(), Some(&rule("task", "deny")));
    }

    #[test]
    fn questions_keep_their_order() {
        let asked = json!({ "questions": [
            { "header": "Which DB?", "question": "Pick", "multiple": true, "options": [{ "label": "A" }, { "label": "B" }] },
            { "header": "", "question": "Name?", "options": [] },
        ] });
        let shown = questions(&asked).unwrap();
        assert_eq!(shown[0]["id"], "question-0-which-db-");
        assert_eq!(shown[0]["multiSelect"], true);
        assert_eq!(shown[1]["id"], "question-1");
        let answers = json!({ "question-1": { "answers": ["x"] }, "question-0-which-db-": { "answers": ["A", "B"] } });
        let given = question_answers(&asked, &answers).unwrap();
        assert_eq!(given, [vec!["A", "B"], vec!["x"]]);
        assert_eq!(question_answers(&asked, &json!({})), None);
        assert_eq!(questions(&json!({ "questions": [{}] })), None);
    }

    #[test]
    fn a_plan_is_what_the_tags_hold() {
        assert_eq!(
            plan("a <proposed_plan>\n# P\n</proposed_plan> b"),
            Some("# P")
        );
        assert_eq!(plan(" all of it "), Some("all of it"));
        assert_eq!(plan(" "), None);
    }

    #[test]
    fn models_need_a_provider() {
        let picked = model(Some("self-hosted/Qwen/Qwen4-32B")).unwrap().unwrap();
        assert_eq!(picked["modelID"], "Qwen/Qwen4-32B");
        assert_eq!(model(Some("default")), Ok(None));
        assert!(model(Some("gpt")).is_err());
        assert_eq!(saint_tool("saint_saint_list"), Some("saint_list"));
        assert_eq!(saint_tool("bash"), None);
    }
}
