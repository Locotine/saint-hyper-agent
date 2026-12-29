//! Turns the "auto" effort into a level for one turn, by what the message asks for (TypeScript
//! `effortRouter.ts`). A failed turn or a retry goes one level higher. "max" is never chosen,
//! because switching to it loses Claude's prompt cache.

use std::sync::LazyLock;

use regex::Regex;

use crate::agent_gateway::auto_effort_levels;

static COMPLEX: LazyLock<Regex> = LazyLock::new(|| {
    words(
        r"architect(?:ure|ural)?|refactor|migrat(?:e|ion)|race\s+condition|deadlock|concurren(?:t|cy)|security|audit|vulnerab|benchmark|optimi[sz](?:e|ation)|memory\s+leak|root\s+cause|end[- ]to[- ]end|e2e|multi[- ]file|cross[- ]package|all\s+phases|kiến\s*trúc|tái\s*cấu\s*trúc|tối\s*ưu|hiệu\s*năng|siêu\s*phức\s*tạp|phức\s*tạp|bảo\s*mật",
    )
});
static RETRY: LazyLock<Regex> = LazyLock::new(|| {
    words(
        r"still\s+fail(?:s|ed|ing)?|still\s+broken|error\s+persists|failed\s+again|retry|fix\s+the\s+(?:error|failure|test)|failing\s+test|vẫn\s+lỗi|chưa\s+pass|sửa\s+lại\s+lỗi|test\s+lỗi",
    )
});
static SIMPLE: LazyLock<Regex> = LazyLock::new(|| {
    words(
        r"typo|rename|comment|docstring|format|one[- ]line|single[- ]line|quick\s+question|what\s+is|explain|summarize|list\s+files|đơn\s*giản|sửa\s*1\s*dòng|đổi\s*tên|giải\s*thích\s*ngắn|tóm\s*tắt",
    )
});
/// Asks for care, in words or by Saint's `/prove`. Claude finds planted mistakes at a low level;
/// a small Codex model finds none below "high".
static CAREFUL: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)^/prove\b|\b(?:thorough(?:ly)?|careful(?:ly)?|kỹ|kĩ|cẩn\s*thận)\b",
    )
});
static BULLET: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?m)^\s*(?:[-*•]|\d+[.)])\s+"));
static STACK_TRACE: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"\bat\s+\S+:\d+:\d+|\bError:|\bAssertionError|\bTS\d{4}:"));

const LADDER: [&str; 4] = ["low", "medium", "high", "xhigh"];

fn pattern(text: &str) -> Regex {
    Regex::new(text).expect("the pattern is valid")
}

fn words(text: &str) -> Regex {
    pattern(&format!(r"(?i)\b(?:{text})\b"))
}

/// How much work `text` asks for, as a step on the ladder, and whether it is a retry.
fn classify(text: &str) -> (usize, bool) {
    let text = text.trim();
    if text.is_empty() {
        return (1, false);
    }
    let length = text.encode_utf16().count();
    let retry = RETRY.is_match(text);
    let complex = COMPLEX.find_iter(text).count();
    let bullets = BULLET.find_iter(text).count();
    // A long text or a long list alone is no hard task: it is mostly a pasted log or a clear
    // spec, and a higher effort then costs time and tokens without a better result.
    if complex >= 2 || (complex == 1 && (length >= 220 || bullets >= 2)) {
        return (2, retry);
    }
    let plain = complex == 0
        && !retry
        && !text.contains("```")
        && !STACK_TRACE.is_match(text)
        && bullets <= 1;
    if plain && length <= 180 && (length <= 90 || SIMPLE.is_match(text)) {
        return (0, false);
    }
    (1, retry)
}

/// The level for a turn that asks for `text`, or `None` when the provider has no "auto".
pub(in crate::rpc) fn route(
    provider: &str,
    model: &str,
    text: &str,
    previous_failed: bool,
) -> Option<&'static str> {
    route_up_to(provider, model, text, previous_failed, None)
}

/// Like [`route`], but never above `limit` when that is a level of the ladder. Any other limit
/// ("auto", "max", none) leaves the choice open.
pub(super) fn route_up_to(
    provider: &str,
    model: &str,
    text: &str,
    previous_failed: bool,
    limit: Option<&str>,
) -> Option<&'static str> {
    let levels = auto_effort_levels(provider, model)?;
    let (mut step, retry) = classify(text);
    if CAREFUL.is_match(text) {
        step = step.max(if provider == "claudeAgent" { 1 } else { 2 });
    }
    let step = step + usize::from(retry || previous_failed);
    let limit = LADDER.iter().position(|level| Some(*level) == limit);
    let step = step.min(limit.unwrap_or(step));
    let lower = LADDER[..=step]
        .iter()
        .rev()
        .find(|level| levels.contains(level));
    lower.or(levels.first()).copied()
}

/// The level for a message that calls Saint's `/deep`: the highest one of the ladder. A level
/// outside it, such as "max", is the user's own choice and stays.
pub(super) fn deepest(provider: &str, model: &str, chosen: Option<&str>) -> Option<&'static str> {
    if chosen.is_some_and(|level| !LADDER.contains(&level)) {
        return None;
    }
    let levels = auto_effort_levels(provider, model)?;
    LADDER
        .iter()
        .rev()
        .find(|level| levels.contains(level))
        .copied()
}

/// Whether the prompt carries Saint's own `/deep` skill.
pub(super) fn is_deep(prompt: &str) -> bool {
    static DEEP: LazyLock<Regex> = LazyLock::new(|| {
        let folder = saint_providers::skills_catalog::BUILTIN_SKILLS_DIR;
        pattern(&format!(
            r#"(?m)^<skill name="deep" path="[^"\n]*{folder}[/\\]"#
        ))
    });
    DEEP.is_match(prompt)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HARD: &str = "Audit the security architecture and refactor the multi-file concurrency deadlock across the workspace.";
    const TYPO: &str = "Fix the typo in README.md";

    #[test]
    fn levels_follow_the_task_and_its_failures() {
        let claude = "claude-sonnet-5";
        let csv = "Add a helper function to parse CSV lines with quoted fields and wire unit tests covering escaped quotes and empty trailing columns.";
        let failing = "The unit test is still failing after that change, please fix the error.";
        for (provider, model, text, failed, expected) in [
            ("claudeAgent", claude, TYPO, false, "low"),
            ("claudeAgent", claude, csv, false, "medium"),
            ("claudeAgent", claude, HARD, false, "high"),
            ("claudeAgent", claude, "", false, "medium"),
            ("codex", "gpt-6-luna", "/prove src/lock.rs", false, "high"),
            ("codex", "gpt-6-luna", "kiểm tra kỹ lại nhé", false, "high"),
            ("claudeAgent", claude, "kiểm tra kỹ lại nhé", false, "medium"),
            ("codex", "gpt-6-luna", "kiểm tra lại nhé", false, "low"),
            ("codex", "gpt-5.4", TYPO, true, "medium"),
            ("codex", "gpt-5.4", HARD, true, "xhigh"),
            ("antigravity", "Gemini 4 Carbon", HARD, true, "high"),
            ("antigravity", "Gemini 4 Carbon", failing, false, "high"),
            ("antigravity", "Gemini 4 Neon", HARD, true, "xhigh"),
            ("claudeAgent", claude, "Tối ưu kiến trúc", false, "high"),
        ] {
            let level = route(provider, model, text, failed);
            assert_eq!(level, Some(expected), "{provider} {model} {text}");
        }
        // A long text or list is no hard task by itself, and no small one either.
        let log = "the worker wrote this line to its log\n".repeat(40);
        let list = "- one\n- two\n- three\n- four\n- five";
        for text in [log.as_str(), list] {
            assert_eq!(route("claudeAgent", claude, text, false), Some("medium"));
            assert_eq!(route("claudeAgent", claude, text, true), Some("high"));
        }
        let hard_list = format!("Refactor the worker:\n{list}");
        assert_eq!(
            route("claudeAgent", claude, &hard_list, false),
            Some("high")
        );
        assert_eq!(route("opencode", "any", TYPO, false), None);
        for (limit, expected) in [
            (Some("low"), "low"),
            (Some("medium"), "medium"),
            (Some("xhigh"), "high"),
            (Some("max"), "high"),
            (Some("auto"), "high"),
            (None, "high"),
        ] {
            let level = route_up_to("claudeAgent", claude, HARD, false, limit);
            assert_eq!(level, Some(expected), "{limit:?}");
        }
        let deep = "<skill name=\"deep\" path=\"/home/a/.saint/builtin-skills/deep/SKILL.md\">\nx";
        assert!(
            is_deep(deep) && !is_deep("a deep look") && !is_deep(&deep.replace("builtin-", ""))
        );
        assert_eq!(
            deepest("claudeAgent", "claude-opus-5-6", Some("low")),
            Some("xhigh")
        );
        assert_eq!(deepest("claudeAgent", "claude-opus-5-6", Some("max")), None);
        assert_eq!(deepest("opencode", "any", None), None);
        // A model Saint knows nothing about still gets the common levels.
        assert_eq!(route("codex", "new-model", HARD, true), Some("high"));
    }
}
