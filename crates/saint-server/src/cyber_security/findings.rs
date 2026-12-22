//! What an assessment found and the gate's verdict (TypeScript `cyberSecurity/findings.ts`).

use serde_json::Value;

/// What one audit step may hand over.
pub(super) const MAX_FINDINGS: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Severity {
    Low,
    Medium,
    High,
    Critical,
}

impl Severity {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "critical" => Some(Self::Critical),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Finding {
    pub title: String,
    pub severity: Severity,
    pub category: String,
    pub file: Option<String>,
    pub line: Option<i64>,
    pub detail: String,
    pub fix: String,
}

/// A JSON string, trimmed and cut to `max` characters; empty for anything else.
pub(super) fn text(value: &Value, max: usize) -> String {
    clip(value.as_str().unwrap_or_default().trim(), max)
}

pub(super) fn clip(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

pub(super) fn or_none(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

/// A handoff's `refs` carry one compact JSON object per finding. Entries that are not findings (a
/// plain file pointer, malformed JSON) are skipped instead of failing the assessment.
pub(super) fn from_refs(refs: &Value, fallback_category: &str) -> Vec<Finding> {
    refs.as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| serde_json::from_str::<Value>(entry.as_str()?).ok())
        .filter_map(|record| {
            Some(Finding {
                title: or_none(text(&record["title"], 200))?,
                severity: Severity::parse(&text(&record["severity"], 16).to_lowercase())?,
                category: or_none(text(&record["category"], 64))
                    .unwrap_or_else(|| fallback_category.to_string()),
                file: or_none(text(&record["file"], 500)),
                line: record["line"].as_i64().filter(|line| *line >= 0),
                detail: text(&record["detail"], 2_000),
                fix: text(&record["fix"], 2_000),
            })
        })
        .take(MAX_FINDINGS)
        .collect()
}

/// `fail` while any unresolved finding reaches the threshold. Takes `(severity, status)` pairs.
pub(super) fn verdict<'a>(
    findings: impl IntoIterator<Item = (&'a str, &'a str)>,
    threshold: &str,
) -> &'static str {
    let threshold = Severity::parse(threshold).unwrap_or(Severity::High);
    let blocked = findings.into_iter().any(|(severity, status)| {
        status != "resolved" && Severity::parse(severity).is_some_and(|s| s >= threshold)
    });
    if blocked {
        "fail"
    } else {
        "pass"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_valid_findings_and_skips_the_rest() {
        let refs = json!([
            r#"{"title":"Injection","severity":"HIGH","file":"api/a.ts","line":12,"fix":"bind it"}"#,
            "apps/web/src/a.ts",
            "{not json",
            r#"{"title":"No severity"}"#,
            r#"{"title":"Bad line","severity":"low","line":-3,"category":"web"}"#,
        ]);
        let found: Vec<_> = from_refs(&refs, "api")
            .into_iter()
            .map(|f| (f.title, f.severity.as_str(), f.category, f.line))
            .collect();
        assert_eq!(
            found,
            [
                ("Injection".into(), "high", "api".into(), Some(12)),
                ("Bad line".into(), "low", "web".into(), None),
            ]
        );
        let many: Vec<String> = (0..40)
            .map(|i| format!(r#"{{"title":"f{i}","severity":"low"}}"#))
            .collect();
        assert_eq!(from_refs(&json!(many), "general").len(), MAX_FINDINGS);
    }

    #[test]
    fn fails_only_while_an_unresolved_finding_reaches_the_threshold() {
        assert_eq!(
            verdict([("medium", "open"), ("high", "open")], "high"),
            "fail"
        );
        assert_eq!(
            verdict([("medium", "open"), ("low", "open")], "high"),
            "pass"
        );
        assert_eq!(
            verdict([("critical", "resolved"), ("low", "open")], "high"),
            "pass"
        );
        assert_eq!(verdict([("low", "triaging")], "low"), "fail");
    }
}
