//! The settings an ACP session advertises (`configOptions`, `modes`) and the mode a turn runs in.

use serde_json::Value;

use super::{text, NAME};

/// `(value, name)` of a select option's entries, groups included.
pub(super) fn choices(option: &Value) -> Vec<(String, String)> {
    let entries = option["options"].as_array().into_iter().flatten();
    entries
        .flat_map(|entry| match entry["options"].as_array() {
            Some(group) => group.iter().collect(),
            None => vec![entry],
        })
        .filter_map(|entry| {
            let value = text(&entry["value"])?;
            Some((
                value.to_string(),
                text(&entry["name"]).unwrap_or(value).into(),
            ))
        })
        .collect()
}

/// The select option with this id or category.
pub(super) fn select<'a>(options: &'a [Value], id: &str, category: &str) -> Option<&'a Value> {
    options.iter().find(|option| {
        option["type"] == "select" && (option["id"] == id || option["category"] == category)
    })
}

/// Lowercase words, so `Accept-Edits` equals `accept edits`.
fn words(value: &str) -> String {
    let split = value.split(|c: char| !c.is_ascii_alphanumeric());
    let words: Vec<String> = split
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect();
    words.join(" ")
}

/// The modes a session offers, from both places agents list them.
pub(super) struct Modes {
    pub current: Option<String>,
    pub offered: Vec<(String, String)>,
}

impl Modes {
    pub fn read(modes: &Value, options: &[Value]) -> Self {
        let config = select(options, "mode", "mode");
        let mut offered: Vec<(String, String)> = modes["availableModes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|mode| {
                let id = text(&mode["id"])?;
                Some((id.to_string(), text(&mode["name"]).unwrap_or(id).into()))
            })
            .collect();
        for choice in config.map(choices).unwrap_or_default() {
            if !offered.iter().any(|(id, _)| *id == choice.0) {
                offered.push(choice);
            }
        }
        let current = text(&modes["currentModeId"])
            .or_else(|| config.and_then(|config| text(&config["currentValue"])));
        Self {
            current: current.map(str::to_string),
            offered,
        }
    }

    fn missing(&self, needed: &str) -> String {
        if self.offered.is_empty() {
            return format!("{NAME} needs a session mode for {needed}, but offers none.");
        }
        let offered: Vec<String> = self
            .offered
            .iter()
            .map(|(id, name)| format!("{id} ({name})"))
            .collect();
        format!(
            "{NAME} offers no session mode for {needed}. Available modes: {}",
            offered.join(", ")
        )
    }

    /// The mode a turn must run in; `None` leaves the session's own. An error means the turn
    /// must not run, because nothing would hold it to what the user chose.
    pub fn wanted(&self, runtime_mode: &str, plan: bool) -> Result<Option<String>, String> {
        let target = match (plan, runtime_mode) {
            (true, _) => "plan",
            (_, "auto") => "auto",
            _ => "default",
        };
        if self.offered.iter().any(|(id, _)| id == target) {
            Ok(Some(target.into()))
        } else if plan {
            Err(self.missing("planning"))
        } else if runtime_mode == "full-access" {
            Ok(None)
        } else {
            Err(self.missing(&format!("runtime mode \"{runtime_mode}\"")))
        }
    }
}

/// `Gemini Pro (High)` as its lowercase name and effort.
pub(super) fn label(name: &str) -> (String, Option<String>) {
    let name = name.trim().to_lowercase();
    let parts = name
        .strip_suffix(')')
        .and_then(|rest| rest.rsplit_once(" ("));
    match parts {
        Some((model, effort)) => (model.trim().into(), Some(effort.trim().into())),
        None => (name, None),
    }
}

const EFFORTS: [&str; 6] = ["low", "medium", "high", "xhigh", "max", "thinking"];

/// Antigravity's model for a selection, among `(value, name)` entries that are one per effort
/// (TypeScript `matchAdvertisedModelOption`).
pub(super) fn antigravity_model(
    offered: &[(String, String)],
    model: &str,
    effort: Option<&str>,
) -> Option<String> {
    let (base, own) = label(model);
    let rank = |effort: &str| EFFORTS.iter().position(|known| *known == effort);
    let value = |(value, _): &(String, String)| value.clone();
    if let Some(wanted) = own.or(effort.map(str::to_lowercase)) {
        let variants: Vec<_> = offered
            .iter()
            .filter_map(|entry| {
                let (name, effort) = label(&entry.1);
                effort
                    .filter(|_| name == base)
                    .map(|effort| (entry, effort))
            })
            .collect();
        if let Some((entry, _)) = variants.iter().find(|(_, effort)| *effort == wanted) {
            return Some(value(entry));
        }
        if let (Some(target), false) = (rank(&wanted), variants.is_empty()) {
            // The nearest effort, the higher one of two equally near.
            let nearest = variants
                .iter()
                .filter_map(|(entry, effort)| Some((rank(effort)?, entry)))
                .min_by_key(|(rank, _)| (rank.abs_diff(target), EFFORTS.len() - rank));
            // Named tiers have no effort: the first is the lowest.
            let index = match target {
                0 => 0,
                1 => variants.len() / 2,
                _ => variants.len() - 1,
            };
            return Some(value(nearest.map_or(variants[index].0, |(_, entry)| entry)));
        }
    }
    let full = model.trim().to_lowercase();
    let same = |text: &str| {
        let text = text.trim().to_lowercase();
        text == full || text == base
    };
    let family = |names: &[&str]| {
        let has = |text: &str| {
            let all = words(text);
            let mut split = all.split(' ');
            all.starts_with("gemini") && split.any(|word| names.contains(&word))
        };
        let fits = |entry: &&(String, String)| has(&entry.1) && !words(&entry.1).contains("image");
        has(&base).then(|| offered.iter().find(fits)).flatten()
    };
    offered
        .iter()
        .find(|(value, name)| same(value) || same(name))
        .or_else(|| offered.iter().find(|(_, name)| label(name).0 == base))
        .or_else(|| family(&["flash"]))
        .or_else(|| family(&["pro", "argon"]))
        .map(value)
}

/// What a planning turn is told besides its mode.
pub(super) fn plan_prompt(prompt: &str) -> String {
    let opening = format!("Saint {NAME} plan mode is active.");
    let rules = "Do not implement or mutate files in this turn.\nDo not ask follow-up questions or wait for confirmation; if scope is ambiguous, choose a reasonable default and state the assumption in the plan.\nWhen ready, create the final implementation plan.";
    let request = prompt.trim();
    if request.is_empty() {
        return format!("{opening}\n{rules}");
    }
    format!("{opening}\n{rules}\n\nUser request:\n{request}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn modes(ids: &[&str]) -> Modes {
        let offered: Vec<Value> = ids
            .iter()
            .map(|id| json!({ "id": id, "name": id }))
            .collect();
        Modes::read(&json!({ "availableModes": offered }), &[])
    }

    #[test]
    fn planning_needs_a_mode_that_enforces_it() {
        let wanted = |ids: &[&str], runtime, plan| modes(ids).wanted(runtime, plan).map_err(|_| ());
        let some = |id: &str| Ok(Some(id.to_string()));
        assert_eq!(
            wanted(&["default", "plan"], "full-access", true),
            some("plan")
        );
        assert_eq!(wanted(&["default"], "full-access", true), Err(()));
        assert_eq!(wanted(&["default", "auto"], "auto", false), some("auto"));
        assert_eq!(wanted(&[], "full-access", false), Ok(None));
        assert_eq!(wanted(&[], "approval-required", false), Err(()));
    }

    #[test]
    fn antigravity_models_match_the_nearest_effort() {
        let offered: Vec<(String, String)> = [
            ("g-low", "Gemini Pro (Low)"),
            ("g-high", "Gemini Pro (High)"),
            ("c", "Claude Opus (Thinking)"),
            ("f", "Gemini 4 Flash"),
        ]
        .map(|(value, name)| (value.into(), name.into()))
        .into();
        let find = |model: &str, effort| antigravity_model(&offered, model, effort);
        assert_eq!(find("Gemini Pro", Some("low")).as_deref(), Some("g-low"));
        assert_eq!(
            find("Gemini Pro", Some("medium")).as_deref(),
            Some("g-high")
        );
        assert_eq!(
            find("Gemini Pro (High)", Some("low")).as_deref(),
            Some("g-high")
        );
        assert_eq!(find("claude opus", None).as_deref(), Some("c"));
        assert_eq!(find("g-low", None).as_deref(), Some("g-low"));
        assert_eq!(find("Gemini 3 Flash", None).as_deref(), Some("f"));
        assert_eq!(find("Other", None), None);
    }

    #[test]
    fn modes_are_read_from_config_options_too() {
        let options = [json!({ "id": "mode", "type": "select", "category": "mode",
            "currentValue": "default", "options": [{ "name": "All", "options": [
                { "value": "default", "name": "Default" }, { "value": "plan", "name": "Plan" }] }] })];
        let modes = Modes::read(&Value::Null, &options);
        assert_eq!(modes.current.as_deref(), Some("default"));
        assert_eq!(modes.offered.len(), 2);
        assert!(plan_prompt(" do it ").ends_with("User request:\ndo it"));
    }
}
