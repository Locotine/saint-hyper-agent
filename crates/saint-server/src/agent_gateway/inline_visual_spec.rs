//! The inline visual component spec (TypeScript `contracts/inlineVisualSpec.ts`), decoded the
//! way Effect Schema decodes it: strings trimmed, unknown keys dropped, keys in schema order,
//! and the first failure reported with Effect's wording and path. Also the formula compiler
//! of `shared/inlineVisualFormula.ts`, used to check calculator outputs.

use std::collections::HashSet;
use std::fmt::Write as _;

use serde_json::{Map, Value};

pub(super) const INLINE_VISUAL_MAX_BLOCKS: usize = 16;
pub(super) const INLINE_VISUAL_BLOCK_TYPES: [&str; 11] = [
    "markdown",
    "stats",
    "bar-chart",
    "line-chart",
    "table",
    "list",
    "callout",
    "compare",
    "calculator",
    "choices",
    "tabs",
];
const TONES: &[&str] = &["neutral", "accent", "success", "warning", "danger"];

/// A decoded value that serializes like JavaScript `JSON.stringify`, keys in insertion order.
#[derive(Debug, Clone)]
pub(super) enum Js {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Js>),
    Obj(Vec<(String, Js)>),
}

impl Js {
    /// A JSON value as written (object keys in the order the value holds them).
    pub(super) fn from_value(value: &Value) -> Js {
        match value {
            Value::Null => Js::Null,
            Value::Bool(b) => Js::Bool(*b),
            Value::Number(n) => Js::Num(n.as_f64().unwrap_or_default()),
            Value::String(s) => Js::Str(s.clone()),
            Value::Array(items) => Js::Arr(items.iter().map(Js::from_value).collect()),
            Value::Object(map) => Js::Obj(
                map.iter()
                    .map(|(k, v)| (k.clone(), Js::from_value(v)))
                    .collect(),
            ),
        }
    }

    pub(super) fn stringify(&self, out: &mut String) {
        match self {
            Js::Null => out.push_str("null"),
            Js::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Js::Num(n) => out.push_str(&js_number(*n)),
            Js::Str(s) => out.push_str(&Value::from(s.as_str()).to_string()),
            Js::Arr(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.stringify(out);
                }
                out.push(']');
            }
            Js::Obj(entries) => {
                out.push('{');
                for (i, (key, value)) in entries.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    let _ = write!(out, "{}:", Value::from(key.as_str()));
                    value.stringify(out);
                }
                out.push('}');
            }
        }
    }
}

/// JavaScript `Number.prototype.toString` for a finite number.
pub(super) fn js_number(n: f64) -> String {
    if n == 0.0 {
        return "0".into();
    }
    if !n.is_finite() {
        return if n.is_nan() {
            "NaN".into()
        } else if n > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        };
    }
    // Rust's `{:e}` gives the shortest round-trip digits, as ECMAScript requires.
    let sci = format!("{:e}", n.abs());
    let (mantissa, exponent) = sci.split_once('e').unwrap_or((&sci, "0"));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let k = digits.len() as i64;
    let n_exp = exponent.parse::<i64>().unwrap_or(0) + 1;
    let body = if k <= n_exp && n_exp <= 21 {
        format!("{digits}{}", "0".repeat((n_exp - k) as usize))
    } else if 0 < n_exp && n_exp <= 21 {
        format!(
            "{}.{}",
            &digits[..n_exp as usize],
            &digits[n_exp as usize..]
        )
    } else if -6 < n_exp && n_exp <= 0 {
        format!("0.{}{digits}", "0".repeat((-n_exp) as usize))
    } else {
        let e = n_exp - 1;
        let sign = if e >= 0 { "+" } else { "-" };
        if k == 1 {
            format!("{digits}e{sign}{}", e.abs())
        } else {
            format!("{}.{}e{sign}{}", &digits[..1], &digits[1..], e.abs())
        }
    };
    if n < 0.0 {
        format!("-{body}")
    } else {
        body
    }
}

/// How Effect prints the value it got: JSON, with JavaScript number formatting.
pub(super) fn shown(value: &Value) -> String {
    let mut out = String::new();
    raw_js(value).stringify(&mut out);
    out
}

fn raw_js(value: &Value) -> Js {
    match value {
        Value::Null => Js::Null,
        Value::Bool(b) => Js::Bool(*b),
        Value::Number(n) => Js::Num(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => Js::Str(s.clone()),
        Value::Array(items) => Js::Arr(items.iter().map(raw_js).collect()),
        Value::Object(map) => Js::Obj(map.iter().map(|(k, v)| (k.clone(), raw_js(v))).collect()),
    }
}

#[derive(Clone)]
enum Seg {
    Key(&'static str),
    Index(usize),
}

#[derive(Clone, Default)]
struct Path(Vec<Seg>);

impl Path {
    fn key(&self, key: &'static str) -> Path {
        let mut next = self.clone();
        next.0.push(Seg::Key(key));
        next
    }
    fn index(&self, index: usize) -> Path {
        let mut next = self.clone();
        next.0.push(Seg::Index(index));
        next
    }
    fn render(&self) -> String {
        self.0
            .iter()
            .map(|seg| match seg {
                Seg::Key(key) => format!("[{}]", Value::from(*key)),
                Seg::Index(index) => format!("[{index}]"),
            })
            .collect()
    }
}

struct Issue {
    message: String,
    path: Path,
}

type Decoded<T> = Result<T, Vec<Issue>>;

fn fail<T>(message: impl Into<String>, path: &Path) -> Decoded<T> {
    Err(vec![Issue {
        message: message.into(),
        path: path.clone(),
    }])
}

/// JavaScript `String.prototype.trim`.
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn text_checks(raw: &str, max: usize, path: &Path) -> Decoded<Js> {
    let trimmed = js_trim(raw);
    if trimmed.is_empty() {
        return fail(
            "Expected a value with a length of at least 1, got \"\"",
            path,
        );
    }
    if utf16_len(trimmed) > max {
        return fail(
            format!(
                "Expected a value with a length of at most {max}, got {}",
                Value::from(trimmed)
            ),
            path,
        );
    }
    Ok(Js::Str(trimmed.to_string()))
}

/// The fields of one struct, decoded in schema order.
struct Fields<'a> {
    map: &'a Map<String, Value>,
    path: &'a Path,
    out: Vec<(String, Js)>,
}

impl<'a> Fields<'a> {
    fn new(map: &'a Map<String, Value>, path: &'a Path, kind: &'static str) -> Self {
        Self {
            map,
            path,
            out: vec![("type".to_string(), Js::Str(kind.to_string()))],
        }
    }

    fn plain(map: &'a Map<String, Value>, path: &'a Path) -> Self {
        Self {
            map,
            path,
            out: Vec::new(),
        }
    }

    fn done(self) -> Js {
        Js::Obj(self.out)
    }

    fn required(&self, key: &'static str) -> Decoded<&'a Value> {
        self.map
            .get(key)
            .map_or_else(|| fail("Missing key", &self.path.key(key)), Ok)
    }

    fn text(&mut self, key: &'static str, max: usize) -> Decoded<()> {
        let path = self.path.key(key);
        let value = self.required(key)?;
        let Value::String(raw) = value else {
            return fail(format!("Expected string, got {}", shown(value)), &path);
        };
        let decoded = text_checks(raw, max, &path)?;
        self.out.push((key.to_string(), decoded));
        Ok(())
    }

    fn opt_text(&mut self, key: &'static str, max: usize) -> Decoded<()> {
        let Some(value) = self.map.get(key) else {
            return Ok(());
        };
        let path = self.path.key(key);
        let Value::String(raw) = value else {
            return fail(
                format!("Expected string | undefined, got {}", shown(value)),
                &path,
            );
        };
        let decoded = text_checks(raw, max, &path)?;
        self.out.push((key.to_string(), decoded));
        Ok(())
    }

    fn finite(&mut self, key: &'static str) -> Decoded<()> {
        let path = self.path.key(key);
        let value = self.required(key)?;
        let Some(n) = value.as_f64() else {
            return fail(format!("Expected number, got {}", shown(value)), &path);
        };
        self.out.push((key.to_string(), Js::Num(n)));
        Ok(())
    }

    /// An optional number, with an extra check that returns a failure message.
    fn opt_number(
        &mut self,
        key: &'static str,
        check: impl Fn(f64) -> Option<String>,
    ) -> Decoded<()> {
        let Some(value) = self.map.get(key) else {
            return Ok(());
        };
        let path = self.path.key(key);
        let Some(n) = value.as_f64() else {
            return fail(
                format!("Expected number | undefined, got {}", shown(value)),
                &path,
            );
        };
        if let Some(message) = check(n) {
            return fail(message, &path);
        }
        self.out.push((key.to_string(), Js::Num(n)));
        Ok(())
    }

    fn opt_bool(&mut self, key: &'static str) -> Decoded<()> {
        let Some(value) = self.map.get(key) else {
            return Ok(());
        };
        let Value::Bool(b) = value else {
            return fail(
                format!("Expected boolean | undefined, got {}", shown(value)),
                &self.path.key(key),
            );
        };
        self.out.push((key.to_string(), Js::Bool(*b)));
        Ok(())
    }

    fn opt_literal(&mut self, key: &'static str, allowed: &[&str]) -> Decoded<()> {
        let Some(value) = self.map.get(key) else {
            return Ok(());
        };
        let union = allowed
            .iter()
            .map(|a| format!("\"{a}\""))
            .collect::<Vec<_>>()
            .join(" | ");
        match value {
            Value::String(s) if allowed.contains(&s.as_str()) => {
                self.out.push((key.to_string(), Js::Str(s.clone())));
                Ok(())
            }
            Value::String(_) => fail(
                format!("Expected {union}, got {}", shown(value)),
                &self.path.key(key),
            ),
            _ => fail(
                format!("Expected {union} | undefined, got {}", shown(value)),
                &self.path.key(key),
            ),
        }
    }

    fn calculator_id(&mut self, key: &'static str, optional: bool) -> Decoded<()> {
        let path = self.path.key(key);
        let value = match self.map.get(key) {
            None if optional => return Ok(()),
            None => return fail("Missing key", &path),
            Some(value) => value,
        };
        let Value::String(id) = value else {
            let expected = if optional {
                "string | undefined"
            } else {
                "string"
            };
            return fail(format!("Expected {expected}, got {}", shown(value)), &path);
        };
        if !is_calculator_id(id) {
            return fail(
                format!(
                    "Expected a string matching the RegExp ^[A-Za-z_][A-Za-z0-9_]{{0,31}}$, got {}",
                    shown(value)
                ),
                &path,
            );
        }
        self.out.push((key.to_string(), Js::Str(id.clone())));
        Ok(())
    }

    fn list(
        &mut self,
        key: &'static str,
        min: usize,
        max: usize,
        item: impl Fn(&Value, &Path) -> Decoded<Js>,
    ) -> Decoded<()> {
        let path = self.path.key(key);
        let value = self.required(key)?;
        let decoded = list(value, &path, min, max, item)?;
        self.out.push((key.to_string(), decoded));
        Ok(())
    }
}

fn is_calculator_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 32
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

fn list(
    value: &Value,
    path: &Path,
    min: usize,
    max: usize,
    item: impl Fn(&Value, &Path) -> Decoded<Js>,
) -> Decoded<Js> {
    let Value::Array(items) = value else {
        return fail(format!("Expected array, got {}", shown(value)), path);
    };
    let decoded = items
        .iter()
        .enumerate()
        .map(|(index, entry)| item(entry, &path.index(index)))
        .collect::<Decoded<Vec<_>>>()?;
    if items.len() < min {
        return fail(
            format!(
                "Expected a value with a length of at least {min}, got {}",
                shown(value)
            ),
            path,
        );
    }
    if items.len() > max {
        return fail(
            format!(
                "Expected a value with a length of at most {max}, got {}",
                shown(value)
            ),
            path,
        );
    }
    Ok(Js::Arr(decoded))
}

fn object<'a>(value: &'a Value, path: &Path) -> Decoded<&'a Map<String, Value>> {
    value.as_object().map_or_else(
        || fail(format!("Expected object, got {}", shown(value)), path),
        Ok,
    )
}

fn text_item(max: usize) -> impl Fn(&Value, &Path) -> Decoded<Js> {
    move |value, path| match value {
        Value::String(raw) => text_checks(raw, max, path),
        other => fail(format!("Expected string, got {}", shown(other)), path),
    }
}

fn union_text(include_tabs: bool) -> String {
    let count = if include_tabs { 11 } else { 10 };
    let members: Vec<String> = INLINE_VISUAL_BLOCK_TYPES[..count]
        .iter()
        .map(|t| format!("{{ readonly \"type\": \"{t}\", ... }}"))
        .collect();
    format!("Expected {}", members.join(" | "))
}

fn leaf_fields(kind: &'static str, f: &mut Fields<'_>) -> Decoded<()> {
    match kind {
        "markdown" => f.text("text", 8_000),
        "stats" => f.list("items", 1, 6, |v, p| {
            let mut g = Fields::plain(object(v, p)?, p);
            g.text("label", 60)?;
            g.text("value", 40)?;
            g.opt_text("detail", 80)?;
            g.opt_literal("trend", &["up", "down", "flat"])?;
            g.opt_literal("tone", TONES)?;
            Ok(g.done())
        }),
        "bar-chart" => {
            f.opt_text("title", 120)?;
            f.opt_text("unit", 12)?;
            f.list("items", 1, 40, |v, p| {
                let mut g = Fields::plain(object(v, p)?, p);
                g.text("label", 60)?;
                g.finite("value")?;
                g.opt_number("baseline", |_| None)?;
                g.opt_bool("highlight")?;
                Ok(g.done())
            })?;
            f.opt_literal("sort", &["none", "value"])?;
            f.opt_text("baselineLabel", 24)?;
            f.opt_text("valueLabel", 24)?;
            f.opt_literal("better", &["lower", "higher"])
        }
        "line-chart" => {
            f.opt_text("title", 120)?;
            f.opt_text("unit", 12)?;
            f.list("labels", 2, 200, text_item(24))?;
            f.list("series", 1, 6, |v, p| {
                let mut g = Fields::plain(object(v, p)?, p);
                g.text("name", 40)?;
                g.list("values", 2, 200, |v, p| match v {
                    Value::Null => Ok(Js::Null),
                    Value::Number(n) => Ok(Js::Num(n.as_f64().unwrap_or(f64::NAN))),
                    other => fail(format!("Expected number | null, got {}", shown(other)), p),
                })?;
                Ok(g.done())
            })
        }
        "table" => {
            f.opt_text("title", 120)?;
            f.list("columns", 1, 10, |v, p| {
                let mut g = Fields::plain(object(v, p)?, p);
                g.text("label", 60)?;
                g.opt_literal("format", &["text", "number", "percent"])?;
                Ok(g.done())
            })?;
            f.list("rows", 1, 200, |v, p| {
                list(v, p, 1, 10, |cell, p| match cell {
                    Value::Null => Ok(Js::Null),
                    Value::Number(n) => Ok(Js::Num(n.as_f64().unwrap_or(f64::NAN))),
                    Value::String(s) if utf16_len(s) <= 400 => Ok(Js::Str(s.clone())),
                    Value::String(s) => fail(
                        format!(
                            "Expected a value with a length of at most 400, got {}",
                            Value::from(s.as_str())
                        ),
                        p,
                    ),
                    other => fail(
                        format!("Expected string | number | null, got {}", shown(other)),
                        p,
                    ),
                })
            })?;
            f.opt_number("highlightRow", |n| {
                if n.fract() != 0.0 {
                    Some(format!("Expected an integer, got {}", js_number(n)))
                } else if n < 0.0 {
                    Some(format!(
                        "Expected a value greater than or equal to 0, got {}",
                        js_number(n)
                    ))
                } else {
                    None
                }
            })
        }
        "list" => {
            f.opt_text("title", 120)?;
            f.opt_literal("style", &["bullets", "numbered", "checklist", "steps"])?;
            f.list("items", 1, 40, |v, p| {
                let mut g = Fields::plain(object(v, p)?, p);
                g.text("title", 200)?;
                g.opt_text("detail", 400)?;
                g.opt_literal("status", &["done", "current", "pending", "failed"])?;
                g.opt_literal("tone", TONES)?;
                Ok(g.done())
            })
        }
        "callout" => {
            f.opt_literal("tone", &["info", "success", "warning", "danger"])?;
            f.opt_text("title", 120)?;
            f.text("text", 1_000)
        }
        "compare" => f.list("options", 2, 4, |v, p| {
            let mut g = Fields::plain(object(v, p)?, p);
            g.text("title", 60)?;
            g.opt_text("subtitle", 80)?;
            g.opt_bool("highlight")?;
            g.list("points", 1, 12, |v, p| {
                let mut h = Fields::plain(object(v, p)?, p);
                h.text("label", 60)?;
                h.text("value", 120)?;
                Ok(h.done())
            })?;
            Ok(g.done())
        }),
        "calculator" => {
            f.opt_text("title", 120)?;
            f.list("inputs", 1, 8, |v, p| {
                let mut g = Fields::plain(object(v, p)?, p);
                g.calculator_id("id", false)?;
                g.text("label", 60)?;
                g.finite("value")?;
                g.opt_number("min", |_| None)?;
                g.opt_number("max", |_| None)?;
                g.opt_number("step", |n| {
                    (n <= 0.0)
                        .then(|| format!("Expected a value greater than 0, got {}", js_number(n)))
                })?;
                g.opt_text("unit", 12)?;
                Ok(g.done())
            })?;
            f.list("outputs", 1, 8, |v, p| {
                let mut g = Fields::plain(object(v, p)?, p);
                g.calculator_id("id", true)?;
                g.text("label", 60)?;
                g.text("formula", 300)?;
                g.opt_text("unit", 12)?;
                g.opt_text("prefix", 4)?;
                g.opt_number("decimals", |n| {
                    if n.fract() != 0.0 {
                        Some(format!("Expected an integer, got {}", js_number(n)))
                    } else if !(0.0..=6.0).contains(&n) {
                        Some(format!(
                            "Expected a value between 0 and 6, got {}",
                            js_number(n)
                        ))
                    } else {
                        None
                    }
                })?;
                g.opt_bool("emphasis")?;
                Ok(g.done())
            })
        }
        "choices" => {
            f.opt_text("prompt", 200)?;
            f.list("options", 1, 6, |v, p| {
                let mut g = Fields::plain(object(v, p)?, p);
                g.text("label", 80)?;
                g.opt_text("description", 160)?;
                g.opt_text("message", 1_000)?;
                Ok(g.done())
            })
        }
        // `leaf_kind` only passes the ten leaf types.
        other => fail(format!("Unknown block type \"{other}\"."), f.path),
    }
}

fn leaf_kind(map: &Map<String, Value>) -> Option<&'static str> {
    let kind = map.get("type")?.as_str()?;
    INLINE_VISUAL_BLOCK_TYPES[..10]
        .iter()
        .find(|t| **t == kind)
        .copied()
}

/// `InlineVisualLeafBlock`: a block inside a tab.
fn leaf_block(value: &Value, path: &Path) -> Decoded<Js> {
    let Some((map, kind)) = value
        .as_object()
        .and_then(|map| leaf_kind(map).map(|kind| (map, kind)))
    else {
        return fail(format!("{}, got {}", union_text(false), shown(value)), path);
    };
    let mut fields = Fields::new(map, path, kind);
    leaf_fields(kind, &mut fields)?;
    Ok(fields.done())
}

/// `InlineVisualBlock`: any leaf block, or tabs.
fn block(value: &Value, path: &Path) -> Decoded<Js> {
    let Some(map) = value.as_object() else {
        return fail(format!("{}, got {}", union_text(true), shown(value)), path);
    };
    if map.get("type").and_then(Value::as_str) != Some("tabs") {
        return leaf_block(value, path);
    }
    let mut fields = Fields::new(map, path, "tabs");
    let tabs = fields.list("tabs", 2, 6, |v, p| {
        let mut g = Fields::plain(object(v, p)?, p);
        g.text("label", 40)?;
        g.list("blocks", 1, INLINE_VISUAL_MAX_BLOCKS, leaf_block)?;
        Ok(g.done())
    });
    match tabs {
        Ok(()) => Ok(fields.done()),
        // Effect tried both union members: the tabs failure, then the leaf union's.
        Err(mut issues) => {
            issues.push(Issue {
                message: format!("{}, got {}", union_text(false), shown(value)),
                path: path.clone(),
            });
            Err(issues)
        }
    }
}

/// Decodes `{ blocks }` like `Schema.decodeUnknownSync(InlineVisualSpec)`: the normalized
/// blocks, or Effect's message.
pub(super) fn decode_blocks(raw: &Value) -> Result<Vec<Js>, String> {
    let path = Path::default().key("blocks");
    match list(raw, &path, 1, INLINE_VISUAL_MAX_BLOCKS, block) {
        Ok(Js::Arr(blocks)) => Ok(blocks),
        Ok(_) => Ok(Vec::new()),
        Err(issues) => Err(issues
            .iter()
            .map(|issue| format!("{}\n  at {}", issue.message, issue.path.render()))
            .collect::<Vec<_>>()
            .join("\n")),
    }
}

// --- Formulas (TypeScript `compileInlineVisualFormula`) -----------------------------------

fn tokenize(source: &str) -> Result<Vec<String>, String> {
    let chars: Vec<char> = source.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    let is_space = |c: char| c.is_whitespace() || c == '\u{feff}';
    while i < chars.len() {
        while i < chars.len() && is_space(chars[i]) {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let start = i;
        let c = chars[i];
        let number_start =
            c.is_ascii_digit() || (c == '.' && chars.get(i + 1).is_some_and(char::is_ascii_digit));
        if number_start {
            if c == '.' {
                i += 1;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
            } else {
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
                if chars.get(i) == Some(&'.') && chars.get(i + 1).is_some_and(char::is_ascii_digit)
                {
                    i += 1;
                    while i < chars.len() && chars[i].is_ascii_digit() {
                        i += 1;
                    }
                }
            }
        } else if c.is_ascii_alphabetic() || c == '_' {
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
        } else {
            if !"+-*/%^(),".contains(c) {
                return Err(format!("unexpected \"{c}\""));
            }
            i += 1;
        }
        tokens.push(chars[start..i].iter().collect());
    }
    Ok(tokens)
}

struct Parser<'a> {
    tokens: Vec<String>,
    position: usize,
    variables: &'a HashSet<String>,
}

impl Parser<'_> {
    fn peek(&self) -> Option<&str> {
        self.tokens.get(self.position).map(String::as_str)
    }

    fn expect(&mut self, token: &str) -> Result<(), String> {
        if self.peek() != Some(token) {
            return Err(format!("expected \"{token}\""));
        }
        self.position += 1;
        Ok(())
    }

    fn additive(&mut self) -> Result<(), String> {
        self.multiplicative()?;
        while matches!(self.peek(), Some("+" | "-")) {
            self.position += 1;
            self.multiplicative()?;
        }
        Ok(())
    }

    fn multiplicative(&mut self) -> Result<(), String> {
        self.unary()?;
        while matches!(self.peek(), Some("*" | "/" | "%")) {
            self.position += 1;
            self.unary()?;
        }
        Ok(())
    }

    fn unary(&mut self) -> Result<(), String> {
        if matches!(self.peek(), Some("-" | "+")) {
            self.position += 1;
            return self.unary();
        }
        self.primary()?;
        if self.peek() == Some("^") {
            self.position += 1;
            self.unary()?;
        }
        Ok(())
    }

    fn primary(&mut self) -> Result<(), String> {
        let Some(token) = self.tokens.get(self.position).cloned() else {
            return Err("formula ends early".into());
        };
        self.position += 1;
        if token == "(" {
            self.additive()?;
            return self.expect(")");
        }
        let first = token.chars().next().unwrap_or(' ');
        if first.is_ascii_digit() || first == '.' {
            return Ok(());
        }
        if first.is_ascii_alphabetic() || first == '_' {
            if self.peek() == Some("(") {
                let arity = match token.as_str() {
                    "min" | "max" => (1, 16),
                    "round" => (1, 2),
                    "floor" | "ceil" | "abs" | "sqrt" => (1, 1),
                    _ => return Err(format!("unknown function \"{token}\"")),
                };
                self.position += 1;
                let mut count = 0;
                if self.peek() != Some(")") {
                    self.additive()?;
                    count += 1;
                    while self.peek() == Some(",") {
                        self.position += 1;
                        self.additive()?;
                        count += 1;
                    }
                }
                self.expect(")")?;
                if count < arity.0 || count > arity.1 {
                    let range = if arity.0 == arity.1 {
                        arity.0.to_string()
                    } else {
                        format!("{} to {}", arity.0, arity.1)
                    };
                    let plural = if range == "1" { "" } else { "s" };
                    return Err(format!("{token} takes {range} value{plural}"));
                }
                return Ok(());
            }
            if !self.variables.contains(&token) {
                return Err(format!("unknown input \"{token}\""));
            }
            return Ok(());
        }
        Err(format!("unexpected \"{token}\""))
    }
}

/// TypeScript `compileInlineVisualFormula`, as a check: the syntax or name error, if any.
pub(super) fn check_formula(source: &str, variables: &HashSet<String>) -> Result<(), String> {
    let tokens = tokenize(source)?;
    let mut parser = Parser {
        tokens,
        position: 0,
        variables,
    };
    parser.additive()?;
    if let Some(token) = parser.peek() {
        return Err(format!("unexpected \"{token}\""));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn err(blocks: Value) -> String {
        decode_blocks(&blocks).expect_err("a decode failure")
    }

    #[test]
    fn numbers_print_like_javascript() {
        for (n, text) in [
            (1e21, "1e+21"),
            (0.1, "0.1"),
            (-0.0, "0"),
            (12345678901234567890.0, "12345678901234567000"),
            (1.5, "1.5"),
            (-1.0, "-1"),
            (1e-7, "1e-7"),
            (0.000001, "0.000001"),
            (123.456, "123.456"),
            (2.5e-8, "2.5e-8"),
        ] {
            assert_eq!(js_number(n), text, "{n}");
        }
    }

    #[test]
    fn decoding_normalizes_like_effect() {
        let blocks = decode_blocks(&json!([
            { "type": "bar-chart", "valueLabel": "v", "items": [{ "highlight": true, "value": 2, "label": " L " }], "title": " T " },
            { "type": "markdown", "text": " hi ", "extra": 1 },
            { "type": "table", "columns": [{ "label": "a" }], "rows": [[1e21, 0.1, -0.0, 12345678901234567890.0]] },
        ]))
        .unwrap();
        let mut out = String::new();
        Js::Arr(blocks).stringify(&mut out);
        assert_eq!(
            out,
            r#"[{"type":"bar-chart","title":"T","items":[{"label":"L","value":2,"highlight":true}],"valueLabel":"v"},{"type":"markdown","text":"hi"},{"type":"table","columns":[{"label":"a"}],"rows":[[1e+21,0.1,0,12345678901234567000]]}]"#
        );
    }

    #[test]
    fn failures_read_like_effect() {
        let leaf = union_text(false);
        let full = union_text(true);
        assert_eq!(
            err(json!([])),
            "Expected a value with a length of at least 1, got []\n  at [\"blocks\"]"
        );
        assert_eq!(
            err(json!("x")),
            "Expected array, got \"x\"\n  at [\"blocks\"]"
        );
        assert_eq!(
            err(json!([{ "type": "nope" }])),
            format!("{leaf}, got {{\"type\":\"nope\"}}\n  at [\"blocks\"][0]")
        );
        assert_eq!(
            err(json!([5])),
            format!("{full}, got 5\n  at [\"blocks\"][0]")
        );
        assert_eq!(
            err(json!([{ "type": "markdown" }])),
            "Missing key\n  at [\"blocks\"][0][\"text\"]"
        );
        assert_eq!(
            err(json!([{ "type": "markdown", "text": "   " }])),
            "Expected a value with a length of at least 1, got \"\"\n  at [\"blocks\"][0][\"text\"]"
        );
        assert_eq!(
            err(json!([{ "type": "stats", "items": [{ "label": "a", "value": "1", "trend": "sideways" }] }])),
            "Expected \"up\" | \"down\" | \"flat\", got \"sideways\"\n  at [\"blocks\"][0][\"items\"][0][\"trend\"]"
        );
        assert_eq!(
            err(json!([{ "type": "stats", "items": [{ "label": "a", "value": "1", "trend": null }] }])),
            "Expected \"up\" | \"down\" | \"flat\" | undefined, got null\n  at [\"blocks\"][0][\"items\"][0][\"trend\"]"
        );
        assert_eq!(
            err(json!([{ "type": "list", "items": [{ "title": "a", "status": "x" }], "style": "y" }])),
            "Expected \"bullets\" | \"numbered\" | \"checklist\" | \"steps\", got \"y\"\n  at [\"blocks\"][0][\"style\"]"
        );
        assert_eq!(
            err(json!([{ "type": "line-chart", "labels": [5], "series": [] }])),
            "Expected string, got 5\n  at [\"blocks\"][0][\"labels\"][0]"
        );
        assert_eq!(
            err(
                json!([{ "type": "table", "columns": [{ "label": "a" }], "rows": [["x"]], "highlightRow": 1.5 }])
            ),
            "Expected an integer, got 1.5\n  at [\"blocks\"][0][\"highlightRow\"]"
        );
        assert_eq!(
            err(json!([{ "type": "calculator", "inputs": [{ "id": "a", "label": "a", "value": 1 }], "outputs": [{ "label": "o", "formula": "1", "decimals": 7 }] }])),
            "Expected a value between 0 and 6, got 7\n  at [\"blocks\"][0][\"outputs\"][0][\"decimals\"]"
        );
        assert_eq!(
            err(json!([{ "type": "calculator", "inputs": [{ "id": "1x", "label": "a", "value": 1 }], "outputs": [{ "label": "o", "formula": "1" }] }])),
            "Expected a string matching the RegExp ^[A-Za-z_][A-Za-z0-9_]{0,31}$, got \"1x\"\n  at [\"blocks\"][0][\"inputs\"][0][\"id\"]"
        );
        assert_eq!(
            err(json!([{ "type": "compare", "options": [{ "title": "a", "points": [{ "label": "x", "value": "y" }], "highlight": 1 }, { "title": "b", "points": [{ "label": "x", "value": "y" }] }] }])),
            "Expected boolean | undefined, got 1\n  at [\"blocks\"][0][\"options\"][0][\"highlight\"]"
        );
        let tab = json!({ "type": "tabs", "tabs": [{ "label": "a", "blocks": [{ "type": "markdown" }] }, { "label": "b", "blocks": [{ "type": "markdown", "text": "x" }] }] });
        assert_eq!(
            err(json!([tab.clone()])),
            format!(
                "Missing key\n  at [\"blocks\"][0][\"tabs\"][0][\"blocks\"][0][\"text\"]\n{leaf}, got {}\n  at [\"blocks\"][0]",
                tab
            )
        );
    }

    #[test]
    fn formulas_compile_like_typescript() {
        let vars: HashSet<String> = ["a".to_string(), "b_2".to_string()].into();
        assert_eq!(check_formula("a * (b_2 + 1.5) ^ -2 % .5", &vars), Ok(()));
        assert_eq!(check_formula("round(a, 2) + max(a, b_2, 3)", &vars), Ok(()));
        assert_eq!(
            check_formula("a $ 2", &vars),
            Err("unexpected \"$\"".into())
        );
        assert_eq!(
            check_formula("c + 1", &vars),
            Err("unknown input \"c\"".into())
        );
        assert_eq!(
            check_formula("pow(a)", &vars),
            Err("unknown function \"pow\"".into())
        );
        assert_eq!(
            check_formula("abs(a, b_2)", &vars),
            Err("abs takes 1 value".into())
        );
        assert_eq!(
            check_formula("round()", &vars),
            Err("round takes 1 to 2 values".into())
        );
        assert_eq!(check_formula("(a + 1", &vars), Err("expected \")\"".into()));
        assert_eq!(
            check_formula("a +", &vars),
            Err("formula ends early".into())
        );
        assert_eq!(
            check_formula("a b_2", &vars),
            Err("unexpected \"b_2\"".into())
        );
        assert_eq!(check_formula("1.", &vars), Err("unexpected \".\"".into()));
    }
}
