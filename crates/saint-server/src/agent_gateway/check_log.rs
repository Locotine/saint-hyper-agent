//! Test, typecheck, lint and build output filter (TypeScript `fastTools/logFilter.ts`):
//! strips ANSI noise and passing walls and keeps structured failure summaries.
//!
//! Lengths count UTF-16 units like JavaScript strings, so summaries and the reported
//! character counts match TypeScript.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use regex::Regex;
use serde_json::{json, Value};

const DEFAULT_MAX_FAILURES: i64 = 30;
const DEFAULT_MAX_DETAIL_LINES: usize = 6;
const MAX_LINE_CHARS: usize = 220;
const MAX_TAIL_LINES_FAIL: usize = 12;
const MAX_TAIL_LINES_PASS: usize = 6;

pub(super) struct CheckLogInput<'a> {
    pub command: &'a str,
    pub args: &'a [String],
    pub stdout: &'a str,
    pub stderr: &'a str,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub runner: &'a str,
    pub max_failures: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
struct Failure {
    title: String,
    location: Option<String>,
    detail: Vec<String>,
}

impl Failure {
    fn to_json(&self) -> Value {
        let mut out = json!({ "title": self.title });
        if let Some(location) = &self.location {
            out["location"] = json!(location);
        }
        out["detail"] = json!(self.detail);
        out
    }
}

struct Extracted {
    summary: String,
    failures: Vec<Failure>,
    total: usize,
    tail: Option<Vec<String>>,
}

impl Extracted {
    fn new(summary: String, all: Vec<Failure>, max: usize) -> Self {
        let total = all.len();
        Self {
            summary,
            failures: all.into_iter().take(max).collect(),
            total,
            tail: None,
        }
    }
}

macro_rules! re {
    ($name:ident, $pattern:expr) => {
        fn $name() -> &'static Regex {
            static RE: OnceLock<Regex> = OnceLock::new();
            RE.get_or_init(|| Regex::new($pattern).expect("check log pattern"))
        }
    };
}

re!(
    ansi_re,
    r"\x1b(?:\[[0-9;?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)|[@-Z\\-_])"
);
re!(
    tsc_paren_re,
    r"^(.+?)\((\d+),(\d+)\):\s+(error|warning)\s+(TS\d+):\s*(.+)$"
);
re!(
    tsc_colon_re,
    r"^(.+?):(\d+):(\d+)\s+-\s+(error|warning)\s+(TS\d+):\s*(.+)$"
);
re!(
    vitest_summary_re,
    r"^\s*(Test Files|Tests|Errors|Start at|Duration)\s+\S"
);
re!(vitest_fail_header_re, r"^\s*FAIL\s+(.+)$");
re!(vitest_frame_re, r"^\s*[❯>]\s+(.+?:\d+:\d+)");
re!(vitest_rule_re, r"^[⎯─━═-]{8,}$");
re!(cargo_error_re, r"^error(?:\[(E\d+)\])?:\s*(.+)$");
re!(cargo_location_re, r"^\s*-->\s+(.+)$");
re!(cargo_test_result_re, r"^test result:\s+(ok|FAILED)\..+$");
re!(cargo_test_stdout_re, r"^----\s+(.+?)\s+stdout\s+----$");
re!(cargo_test_failed_re, r"^test\s+(.+?)\s+\.\.\.\s+FAILED$");
re!(cargo_warning_re, r"^warning(?:\[[^\]]+\])?:");
re!(
    oxlint_summary_re,
    r"Found\s+(\d+)\s+warnings?\s+and\s+(\d+)\s+errors?\."
);
re!(oxlint_error_re, r"^\s*[×✖]\s+(.+)$");
re!(oxlint_loc_re, r"[╭┌]─\[(.+?:\d+:\d+)\]");
re!(
    generic_error_re,
    r"(?i)(?-u:\b)(error|failed|failure|exception|panic|panicked|assertionerror|typeerror|syntaxerror|referenceerror|enoent|eaddrinuse)(?-u:\b)"
);

pub(crate) fn is_error_line(line: &str) -> bool {
    generic_error_re().is_match(line)
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// TypeScript `stripAnsi`.
fn strip_ansi(text: &str) -> String {
    ansi_re().replace_all(text, "").into_owned()
}

/// TypeScript `simulateCarriageReturns`: the final frame of `\r` progress overwrites.
fn simulate_carriage_returns(text: &str) -> String {
    text.split('\n')
        .map(|raw| {
            let line = raw.strip_suffix('\r').unwrap_or(raw);
            if !line.contains('\r') {
                return line.to_string();
            }
            line.split('\r')
                .rev()
                .find(|s| !s.is_empty())
                .unwrap_or("")
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// TypeScript `collapseRepeatedLines`.
fn collapse_repeated_lines(text: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut prev: Option<&str> = None;
    let mut count = 0;
    let flush = |out: &mut Vec<String>, prev: Option<&str>, count: usize| {
        if let Some(line) = prev {
            out.push(if count > 1 {
                format!("{line} [repeated ×{count}]")
            } else {
                line.to_string()
            });
        }
    };
    for line in text.split('\n') {
        if Some(line) == prev {
            count += 1;
        } else {
            flush(&mut out, prev, count);
            prev = Some(line);
            count = 1;
        }
    }
    flush(&mut out, prev, count);
    out.join("\n")
}

fn normalize_text(text: &str) -> String {
    collapse_repeated_lines(&strip_ansi(&simulate_carriage_returns(text)))
}

/// TypeScript `clipLine`: trims the end and cuts at 220 UTF-16 units with an ellipsis.
fn clip(line: &str) -> String {
    let trimmed = line.trim_end();
    let units: Vec<u16> = trimmed.encode_utf16().collect();
    if units.len() <= MAX_LINE_CHARS {
        return trimmed.to_string();
    }
    format!(
        "{}…",
        String::from_utf16_lossy(&units[..MAX_LINE_CHARS - 1])
    )
}

fn non_empty_lines(text: &str) -> Vec<String> {
    text.split('\n')
        .map(|l| l.trim_end().to_string())
        .filter(|l| !l.trim().is_empty())
        .collect()
}

/// The last `n` items.
fn last<T: Clone>(items: &[T], n: usize) -> Vec<T> {
    items[items.len().saturating_sub(n)..].to_vec()
}

/// A compiled pattern, built once per process.
fn regex(pattern: &'static str) -> Regex {
    static CACHE: OnceLock<Mutex<HashMap<&'static str, Regex>>> = OnceLock::new();
    let mut cache = CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache
        .entry(pattern)
        .or_insert_with(|| Regex::new(pattern).expect("check log pattern"))
        .clone()
}

fn is_match(pattern: &'static str, text: &str) -> bool {
    regex(pattern).is_match(text)
}

/// TypeScript `detectCheckLogRunner`: output signatures first, then the command.
fn detect_runner(command: &str, args: &[String], clean: &str) -> &'static str {
    if is_match(r"(?:^|\n)\s*Test Files\s+\d+", clean)
        || is_match(r"(?:^|\n)\s*FAIL\s+\S+.*\s>\s", clean)
        || is_match(r"(?:^|\n)\s*[✓√]\s+\S+.*\(\d+\s*tests?\)", clean)
    {
        return "vitest";
    }
    if is_match(r"(?:^|\n)[^\s(]+\(\d+,\d+\):\s+error\s+TS\d+:", clean)
        || is_match(r"(?:^|\n)[^\s:]+:\d+:\d+\s+-\s+error\s+TS\d+:", clean)
    {
        return "tsc";
    }
    if oxlint_summary_re().is_match(clean)
        || is_match(r"(?m)(?:^|\n)\s*[×✖]\s+.+\([\w/-]+\)\s*$", clean)
    {
        return "oxlint";
    }
    if is_match(r"(?:^|\n)test result:\s+(?:ok|FAILED)\.", clean)
        || is_match(r"(?:^|\n)error\[E\d+\]:", clean)
    {
        return "cargo";
    }
    if is_match(r"(?:^|\n)ℹ\s+tests\s+\d+", clean) || is_match(r"(?:^|\n)✖\s+failing tests:", clean)
    {
        return "node-test";
    }
    let cmd = command.trim().to_lowercase();
    let joined = args.join(" ").to_lowercase();
    if cmd == "vitest" || joined.contains("vitest") {
        return "vitest";
    }
    if cmd == "node" && is_match(r"(?-u:\B)--test(?-u:\b)", &joined) {
        return "node-test";
    }
    if cmd == "tsc" || cmd == "tsgo" || is_match(r"(?-u:\b)(?:tsc|tsgo|typecheck)(?-u:\b)", &joined)
    {
        return "tsc";
    }
    if cmd == "cargo" || cmd == "rustc" {
        return "cargo";
    }
    if cmd == "oxlint" || is_match(r"(?-u:\b)oxlint(?-u:\b)", &joined) {
        return "oxlint";
    }
    if cmd == "bun" || cmd == "bunx" {
        return "bun";
    }
    "generic"
}

fn collapse_spaces(text: &str) -> String {
    regex(r"\s{2,}").replace_all(text, " ").into_owned()
}

fn filter_vitest(clean: &str, ok: bool, max_failures: usize, max_detail: usize) -> Extracted {
    let lines: Vec<&str> = clean.split('\n').collect();
    let summary_parts: Vec<String> = lines
        .iter()
        .map(|l| l.trim())
        .filter(|t| is_match(r"^(Test Files|Tests|Errors|Duration)\s+", t))
        .map(collapse_spaces)
        .collect();
    let latest = last(&summary_parts, 4).join(" | ");
    if ok {
        let summary = if latest.is_empty() {
            "vitest: passed".into()
        } else {
            latest
        };
        return Extracted::new(summary, Vec::new(), max_failures);
    }
    let mut all = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let Some(header) = vitest_fail_header_re().captures(lines[i]) else {
            i += 1;
            continue;
        };
        let title = clip(header[1].trim());
        let mut location: Option<String> = None;
        let mut detail = Vec::new();
        i += 1;
        while i < lines.len() {
            let next = lines[i];
            let trimmed = next.trim();
            if vitest_fail_header_re().is_match(next) || vitest_summary_re().is_match(next) {
                break;
            }
            if trimmed.is_empty()
                || vitest_rule_re().is_match(trimmed)
                || trimmed.starts_with("stdout |")
                || trimmed.starts_with("stderr |")
            {
                i += 1;
                continue;
            }
            if let Some(frame) = vitest_frame_re().captures(next) {
                let frame_loc = frame[1].trim().to_string();
                let external = frame_loc.contains("node_modules");
                if location.is_none() && !external {
                    location = Some(frame_loc.clone());
                }
                if detail.len() < max_detail && !external {
                    detail.push(clip(&format!("at {frame_loc}")));
                }
                i += 1;
                continue;
            }
            if trimmed.starts_with("at ") && trimmed.contains("node_modules") {
                i += 1;
                continue;
            }
            if detail.len() < max_detail {
                detail.push(clip(trimmed));
            }
            i += 1;
        }
        all.push(Failure {
            title,
            location,
            detail,
        });
    }
    if all.is_empty() {
        let generic = filter_generic(clean, false, max_failures, max_detail);
        return Extracted {
            summary: if latest.is_empty() {
                generic.summary
            } else {
                latest
            },
            ..generic
        };
    }
    let summary = if latest.is_empty() {
        format!("vitest: {} failure(s)", all.len())
    } else {
        latest
    };
    Extracted::new(summary, all, max_failures)
}

fn filter_tsc(clean: &str, ok: bool, max_failures: usize, max_detail: usize) -> Extracted {
    let lines: Vec<&str> = clean.split('\n').collect();
    let mut all = Vec::new();
    let mut files: HashSet<String> = HashSet::new();
    let mut warnings = 0;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let Some(m) = tsc_paren_re()
            .captures(line)
            .or_else(|| tsc_colon_re().captures(line))
        else {
            i += 1;
            continue;
        };
        if &m[4] == "warning" {
            warnings += 1;
            i += 1;
            continue;
        }
        files.insert(m[1].to_string());
        let mut detail = Vec::new();
        let mut j = i + 1;
        while j < lines.len() && is_match(r"^\s{2,}\S", lines[j]) {
            if detail.len() < max_detail.min(3) {
                detail.push(clip(lines[j].trim()));
            }
            j += 1;
        }
        all.push(Failure {
            title: clip(&format!("{}: {}", &m[5], m[6].trim())),
            location: Some(format!("{}:{}:{}", &m[1], &m[2], &m[3])),
            detail,
        });
        i = j;
    }
    if ok && all.is_empty() {
        let summary = if warnings > 0 {
            format!("tsc: 0 errors ({warnings} warning(s))")
        } else {
            "tsc: 0 errors".into()
        };
        return Extracted::new(summary, Vec::new(), max_failures);
    }
    if all.is_empty() {
        return filter_generic(clean, ok, max_failures, max_detail);
    }
    let note = if warnings > 0 {
        format!(", {warnings} warning(s)")
    } else {
        String::new()
    };
    let summary = format!(
        "tsc: {} error(s) across {} file(s){note}",
        all.len(),
        files.len()
    );
    Extracted::new(summary, all, max_failures)
}

fn filter_cargo(clean: &str, ok: bool, max_failures: usize, max_detail: usize) -> Extracted {
    let lines: Vec<&str> = clean.split('\n').collect();
    let mut results: Vec<String> = Vec::new();
    let mut warnings = 0;
    for line in &lines {
        let trimmed = line.trim();
        if cargo_test_result_re().is_match(trimmed) {
            results.push(trimmed.to_string());
        } else if cargo_warning_re().is_match(trimmed) {
            warnings += 1;
        }
    }
    let with_warnings = |base: String| {
        if warnings > 0 {
            format!("{base} ({warnings} warning(s))")
        } else {
            base
        }
    };
    if ok {
        let base = if results.is_empty() {
            "cargo: ok".to_string()
        } else {
            last(&results, 3).join(" | ")
        };
        return Extracted::new(with_warnings(base), Vec::new(), max_failures);
    }
    let mut all = Vec::new();
    let mut seen_tests: HashSet<String> = HashSet::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if let Some(err) = cargo_error_re().captures(line) {
            let code = err.get(1).map(|m| m.as_str().to_string());
            let msg = err[2].trim().to_string();
            if code.is_none()
                && is_match(
                    r"(?i)^(?:aborting due to |could not compile |test failed, to rerun)",
                    &msg,
                )
            {
                i += 1;
                continue;
            }
            let mut location = None;
            let mut detail = Vec::new();
            let mut j = i + 1;
            while j < lines.len() {
                let next = lines[j];
                if next.trim().is_empty()
                    || cargo_error_re().is_match(next)
                    || cargo_warning_re().is_match(next)
                {
                    break;
                }
                if let Some(loc) = cargo_location_re().captures(next) {
                    location.get_or_insert_with(|| loc[1].trim().to_string());
                    j += 1;
                    continue;
                }
                if detail.len() < max_detail && next.trim() != "|" {
                    detail.push(clip(next.trim()));
                }
                j += 1;
            }
            let title = match &code {
                Some(code) => format!("error[{code}]: {msg}"),
                None => format!("error: {msg}"),
            };
            all.push(Failure {
                title: clip(&title),
                location,
                detail,
            });
            i = j;
            continue;
        }
        if let Some(stdout) = cargo_test_stdout_re().captures(line.trim()) {
            let name = stdout[1].trim().to_string();
            seen_tests.insert(name.clone());
            let mut location: Option<String> = None;
            let mut detail = Vec::new();
            let mut j = i + 1;
            while j < lines.len() {
                let trimmed = lines[j].trim();
                if cargo_test_stdout_re().is_match(trimmed)
                    || trimmed == "failures:"
                    || cargo_test_result_re().is_match(trimmed)
                {
                    break;
                }
                if !trimmed.is_empty() {
                    if location.is_none() {
                        location = regex(r"panicked at ([^:\s]+:\d+:\d+)")
                            .captures(trimmed)
                            .map(|c| c[1].to_string());
                    }
                    if detail.len() < max_detail {
                        detail.push(clip(trimmed));
                    }
                }
                j += 1;
            }
            all.push(Failure {
                title: clip(&format!("test {name} FAILED")),
                location,
                detail,
            });
            i = j;
            continue;
        }
        i += 1;
    }
    for line in &lines {
        if let Some(failed) = cargo_test_failed_re().captures(line.trim()) {
            let name = failed[1].trim();
            if !seen_tests.contains(name) {
                all.push(Failure {
                    title: clip(&format!("test {name} FAILED")),
                    location: None,
                    detail: Vec::new(),
                });
            }
        }
    }
    if all.is_empty() {
        let generic = filter_generic(clean, false, max_failures, max_detail);
        let summary = last(&results, 2).join(" | ");
        return Extracted {
            summary: if summary.is_empty() {
                generic.summary.clone()
            } else {
                summary
            },
            ..generic
        };
    }
    let base = if results.is_empty() {
        format!("cargo: {} error(s)", all.len())
    } else {
        last(&results, 2).join(" | ")
    };
    Extracted::new(with_warnings(base), all, max_failures)
}

fn filter_oxlint(clean: &str, ok: bool, max_failures: usize, max_detail: usize) -> Extracted {
    let lines: Vec<&str> = clean.split('\n').collect();
    let summary_line = lines
        .iter()
        .rev()
        .map(|l| l.trim())
        .find(|t| oxlint_summary_re().is_match(t))
        .map(str::to_string);
    if ok {
        let summary = summary_line.unwrap_or_else(|| "oxlint: 0 errors".into());
        return Extracted::new(summary, Vec::new(), max_failures);
    }
    let mut all = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let Some(m) = oxlint_error_re().captures(lines[i]) else {
            i += 1;
            continue;
        };
        let title = clip(m[1].trim());
        let mut location = None;
        let mut detail = Vec::new();
        let mut j = i + 1;
        while j < lines.len() {
            let next = lines[j];
            let trimmed = next.trim();
            if trimmed.is_empty()
                || oxlint_error_re().is_match(next)
                || is_match(r"^\s*!\s+", next)
                || oxlint_summary_re().is_match(trimmed)
            {
                break;
            }
            if let Some(loc) = oxlint_loc_re().captures(next) {
                location.get_or_insert_with(|| loc[1].trim().to_string());
                j += 1;
                continue;
            }
            if is_match(r"^[╰└]─", trimmed) {
                j += 1;
                continue;
            }
            if detail.len() < max_detail.min(4) {
                detail.push(clip(trimmed));
            }
            j += 1;
        }
        all.push(Failure {
            title,
            location,
            detail,
        });
        i = j;
    }
    if all.is_empty() {
        let generic = filter_generic(clean, false, max_failures, max_detail);
        return Extracted {
            summary: summary_line.unwrap_or_else(|| generic.summary.clone()),
            ..generic
        };
    }
    let summary = summary_line.unwrap_or_else(|| format!("oxlint: {} error(s)", all.len()));
    Extracted::new(summary, all, max_failures)
}

fn filter_node_test(clean: &str, ok: bool, max_failures: usize, max_detail: usize) -> Extracted {
    let lines: Vec<&str> = clean.split('\n').collect();
    let metrics: Vec<String> = lines
        .iter()
        .map(|l| l.trim())
        .filter(|t| is_match(r"^ℹ\s+(?:tests|suites|pass|fail|duration_ms)\s+\S", t))
        .map(|t| regex(r"^ℹ\s+").replace(t, "").into_owned())
        .collect();
    let latest = last(&metrics, 5).join(" | ");
    let labelled = |fallback: String| {
        if latest.is_empty() {
            fallback
        } else {
            format!("node --test: {latest}")
        }
    };
    if ok {
        return Extracted::new(
            labelled("node --test: passed".into()),
            Vec::new(),
            max_failures,
        );
    }
    let start = lines
        .iter()
        .position(|l| l.trim() == "✖ failing tests:")
        .map_or(0, |i| i + 1);
    let scan = &lines[start..];
    let mut all = Vec::new();
    let mut pending: Option<String> = None;
    let mut i = 0;
    while i < scan.len() {
        let trimmed = scan[i].trim();
        if let Some(rest) = trimmed.strip_prefix("test at") {
            if rest.starts_with(char::is_whitespace) && !rest.trim().is_empty() {
                pending = Some(rest.trim().to_string());
                i += 1;
                continue;
            }
        }
        let Some(m) = regex(r"^✖\s+(.+)$").captures(trimmed) else {
            i += 1;
            continue;
        };
        let title = clip(m[1].trim());
        let mut location = pending.take();
        let mut detail = Vec::new();
        i += 1;
        while i < scan.len() {
            let next = scan[i].trim();
            if next.starts_with("test at ")
                || next.starts_with("✖ ")
                || next.starts_with("✔ ")
                || next.starts_with("ℹ ")
            {
                break;
            }
            let internal = next.contains("node:internal/");
            if location.is_none() && !internal {
                location = regex(r"\(([^()\s]+:\d+:\d+)\)|^at\s+([^()\s]+:\d+:\d+)")
                    .captures(next)
                    .and_then(|c| {
                        c.get(1)
                            .or_else(|| c.get(2))
                            .map(|m| m.as_str().to_string())
                    });
            }
            if !next.is_empty() && !internal && detail.len() < max_detail {
                detail.push(clip(next));
            }
            i += 1;
        }
        all.push(Failure {
            title,
            location,
            detail,
        });
    }
    if all.is_empty() {
        let generic = filter_generic(clean, false, max_failures, max_detail);
        let summary = labelled(generic.summary.clone());
        return Extracted { summary, ..generic };
    }
    let summary = labelled(format!("node --test: {} failure(s)", all.len()));
    Extracted::new(summary, all, max_failures)
}

fn filter_generic(clean: &str, ok: bool, max_failures: usize, max_detail: usize) -> Extracted {
    let lines = non_empty_lines(clean);
    if ok {
        let tail: Vec<String> = last(&lines, MAX_TAIL_LINES_PASS)
            .iter()
            .map(|l| clip(l))
            .collect();
        let summary = tail
            .last()
            .cloned()
            .unwrap_or_else(|| "ok (no output)".into());
        return Extracted {
            summary,
            failures: Vec::new(),
            total: 0,
            tail: (!tail.is_empty()).then_some(tail),
        };
    }
    let mut all = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (i, line) in lines.iter().enumerate() {
        if !is_error_line(line) {
            continue;
        }
        let title = clip(line.trim());
        if !seen.insert(title.clone()) {
            continue;
        }
        let mut detail = Vec::new();
        let mut k = 1;
        while k <= max_detail.min(3) && i + k < lines.len() {
            let ctx = lines[i + k].trim();
            if is_error_line(ctx) {
                break;
            }
            detail.push(clip(ctx));
            k += 1;
        }
        all.push(Failure {
            title,
            location: None,
            detail,
        });
    }
    let tail: Vec<String> = last(&lines, MAX_TAIL_LINES_FAIL)
        .iter()
        .map(|l| clip(l))
        .collect();
    let summary = all
        .first()
        .map(|f| f.title.clone())
        .or_else(|| tail.last().cloned())
        .unwrap_or_else(|| "command failed (no output)".into());
    let mut out = Extracted::new(summary, all, max_failures);
    out.tail = (!tail.is_empty()).then_some(tail);
    out
}

/// JavaScript number output: whole numbers print without a fraction.
fn js_number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9e15 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

/// TypeScript `filterCheckLog`.
pub(super) fn filter_check_log(input: &CheckLogInput<'_>) -> Value {
    let raw = match (input.stdout.is_empty(), input.stderr.is_empty()) {
        (false, false) => format!("{}\n{}", input.stdout, input.stderr),
        (false, true) => input.stdout.to_string(),
        _ => input.stderr.to_string(),
    };
    let clean = normalize_text(&raw);
    let ok = !input.timed_out && input.exit_code == Some(0);
    let runner = if input.runner != "auto" {
        input.runner
    } else {
        detect_runner(input.command, input.args, &clean)
    };
    let max_failures = input
        .max_failures
        .unwrap_or(DEFAULT_MAX_FAILURES)
        .clamp(1, 100) as usize;
    let max_detail = DEFAULT_MAX_DETAIL_LINES.clamp(1, 12);
    let extracted = match runner {
        "vitest" => filter_vitest(&clean, ok, max_failures, max_detail),
        "node-test" => filter_node_test(&clean, ok, max_failures, max_detail),
        "tsc" => filter_tsc(&clean, ok, max_failures, max_detail),
        "cargo" => filter_cargo(&clean, ok, max_failures, max_detail),
        "oxlint" => filter_oxlint(&clean, ok, max_failures, max_detail),
        _ => filter_generic(&clean, ok, max_failures, max_detail),
    };
    let summary = if input.timed_out {
        format!("timed out: {}", extracted.summary)
    } else {
        extracted.summary.clone()
    };
    let failures: Vec<Value> = extracted.failures.iter().map(Failure::to_json).collect();
    let mut payload = json!({ "summary": summary, "failures": failures });
    if let Some(tail) = &extracted.tail {
        payload["tail"] = json!(tail);
    }
    // Key order does not change the length of the serialized payload.
    let raw_chars = utf16_len(&raw);
    let filtered_chars = utf16_len(&payload.to_string());
    let reduction = if raw_chars > 0 {
        (((raw_chars as f64 - filtered_chars as f64) / raw_chars as f64) * 1000.0).round() / 10.0
    } else {
        0.0
    };
    let mut out = json!({
        "ok": ok,
        "exitCode": input.exit_code,
        "timedOut": input.timed_out,
        "runner": runner,
        "summary": summary,
        "rawChars": raw_chars,
        "filteredChars": filtered_chars,
        "reductionPct": js_number(reduction.max(0.0)),
        "totalFailures": extracted.total,
        "truncatedFailures": extracted.total > extracted.failures.len(),
        "failures": failures,
    });
    if let Some(tail) = extracted.tail {
        out["tail"] = json!(tail);
    }
    out
}

/// Whether a test runner that ended well had nothing to run, such as after a filter that matches
/// no test.
pub(super) fn ran_no_tests(log: &str) -> bool {
    static RE: OnceLock<[Regex; 3]> = OnceLock::new();
    let [none, cargo, some] = RE.get_or_init(|| {
        [
            // node:test, bun and Vitest, the last also when its filter left every test out.
            r"(?m)^\S?\s*(tests|pass) 0\s*$|^\s*0 pass\s*$|No test files found|^\s*Tests\s+\d+ (skipped|todo)",
            r"(?m)^test result: ok\. 0 passed",
            r"(?m)^test result: ok\. [1-9]\d* passed",
        ]
        .map(|pattern| Regex::new(pattern).expect("fixed pattern"))
    });
    none.is_match(log) || (cargo.is_match(log) && !some.is_match(log))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Inputs and outputs recorded from TypeScript `filterCheckLog`.
    #[test]
    fn filters_logs_exactly_like_typescript() {
        let cases: Vec<Value> =
            serde_json::from_str(include_str!("check_log.test.json")).expect("fixture");
        for (index, case) in cases.iter().enumerate() {
            let input = &case["input"];
            let args: Vec<String> = input["args"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let output = filter_check_log(&CheckLogInput {
                command: input["command"].as_str().unwrap_or(""),
                args: &args,
                stdout: input["stdout"].as_str().unwrap_or(""),
                stderr: input["stderr"].as_str().unwrap_or(""),
                exit_code: input["exitCode"].as_i64().map(|c| c as i32),
                timed_out: input["timedOut"].as_bool().unwrap_or(false),
                runner: input["runner"].as_str().unwrap_or("auto"),
                max_failures: input["maxFailures"].as_i64(),
            });
            assert_eq!(output, case["output"], "case {index}");
        }
    }

    #[test]
    fn a_run_without_tests_is_told_from_one_with_tests() {
        let cargo = "test result: ok. 0 passed; 0 failed\n";
        for (log, none) in [
            ("ℹ tests 0\nℹ pass 0\n", true),
            ("# tests 0\n# pass 0\n", true),
            ("ℹ tests 10\nℹ pass 10\n", false),
            (" 0 pass\n 0 fail\n", true),
            (" 10 pass\n 0 fail\n", false),
            ("No test files found, exiting with code 0\n", true),
            (" Test Files  1 skipped (1)\n      Tests  5 skipped (5)\n", true),
            ("      Tests  2 passed | 3 skipped (5)\n", false),
            ("ℹ tests 2\nℹ pass 0\nℹ skipped 2\n", true),
            (cargo, true),
            (&format!("{cargo}test result: ok. 3 passed; 0 failed\n"), false),
            ("Finished\n", false),
        ] {
            assert_eq!(ran_no_tests(log), none, "{log}");
        }
    }
}
