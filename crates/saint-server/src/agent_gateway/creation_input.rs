//! Inputs and identities of the thread-creation saga: TypeScript `decodeCreateThreadsInput`
//! (`SaintCreateThreadsInput`, including the `ModelSelection` codec), `creationUtils.ts`
//! (`canonicalJson`, `stableGatewayDigest`, `makeAgentCreationIds`) and
//! `buildPromptThreadTitleFallback`.
//!
//! Effect reports the first issue it meets: unexpected keys of a struct before its fields, the
//! fields in schema order, then array length checks after the items. Messages and paths follow
//! that wording.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::inline_visual_spec::{shown, Js};
use crate::provider_instances::PROVIDER_KINDS;

/// TypeScript `SAINT_GATEWAY_MAX_REQUEST_ID_LENGTH`.
const MAX_REQUEST_ID_CHARS: usize = 256;
/// TypeScript `SAINT_GATEWAY_MAX_THREADS_PER_OPERATION`.
const MAX_THREADS: usize = 20;
const MAX_CONTEXT_MESSAGES: usize = 16;
const MAX_TASK_KEY_CHARS: usize = 128;
const MAX_ROUTING_REASON_CHARS: usize = 500;
const PROVIDER_SLUG_MAX_CHARS: usize = 64;

const SPEC_KEYS: &[&str] = &[
    "prompt",
    "contextMessageIds",
    "notifyCreatorOnComplete",
    "title",
    "target",
    "projectId",
    "environment",
    "baseRef",
    "baseBranch",
    "branchName",
    "runtimeMode",
    "enableComputerControl",
    "taskKey",
    "routingReason",
];
const TARGET_KEYS: &[&str] = &[
    "provider",
    "instanceId",
    "model",
    "options",
    "supportsAutoMode",
];

// ---------------------------------------------------------------------------------------------
// Effect-style issues
// ---------------------------------------------------------------------------------------------

#[derive(Clone)]
enum Seg {
    Key(String),
    Index(usize),
}

#[derive(Clone, Default)]
pub(super) struct Path(Vec<Seg>);

impl Path {
    pub(super) fn key(&self, key: &str) -> Path {
        let mut next = self.clone();
        next.0.push(Seg::Key(key.to_string()));
        next
    }

    pub(super) fn index(&self, index: usize) -> Path {
        let mut next = self.clone();
        next.0.push(Seg::Index(index));
        next
    }

    pub(super) fn issue(&self, message: impl Into<String>) -> String {
        let message = message.into();
        if self.0.is_empty() {
            return message;
        }
        let rendered: String = self
            .0
            .iter()
            .map(|seg| match seg {
                Seg::Key(key) => format!("[{}]", Value::from(key.as_str())),
                Seg::Index(i) => format!("[{i}]"),
            })
            .collect();
        format!("{message}\n  at {rendered}")
    }
}

type Decoded<T> = Result<T, String>;

/// JavaScript `String.prototype.trim` (Effect `Schema.Trim`).
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn literal_union(allowed: &[&str]) -> String {
    allowed
        .iter()
        .map(|a| Value::from(*a).to_string())
        .collect::<Vec<_>>()
        .join(" | ")
}

fn too_short(value: &Js, path: &Path) -> String {
    let mut out = String::new();
    value.stringify(&mut out);
    path.issue(format!(
        "Expected a value with a length of at least 1, got {out}"
    ))
}

fn too_long(max: usize, value: &Js, path: &Path) -> String {
    let mut out = String::new();
    value.stringify(&mut out);
    path.issue(format!(
        "Expected a value with a length of at most {max}, got {out}"
    ))
}

/// The struct's first unexpected key, in key order.
fn excess_key(map: &Map<String, Value>, allowed: &[&str], path: &Path) -> Decoded<()> {
    match map.iter().find(|(key, _)| !allowed.contains(&key.as_str())) {
        Some((key, value)) => Err(path
            .key(key)
            .issue(format!("Unexpected key with value {}", shown(value)))),
        None => Ok(()),
    }
}

/// A string field: `required` reports a missing key; `trim` applies `Schema.Trim`.
pub(super) fn text_field(
    map: &Map<String, Value>,
    key: &str,
    path: &Path,
    required: bool,
    trim: bool,
    min: usize,
    max: Option<usize>,
) -> Decoded<Option<String>> {
    let path = path.key(key);
    let Some(value) = map.get(key) else {
        return if required {
            Err(path.issue("Missing key"))
        } else {
            Ok(None)
        };
    };
    let Some(raw) = value.as_str() else {
        let expected = if required {
            "string"
        } else {
            "string | undefined"
        };
        return Err(path.issue(format!("Expected {expected}, got {}", shown(value))));
    };
    let text = if trim { js_trim(raw) } else { raw };
    if utf16_len(text) < min {
        return Err(too_short(&Js::Str(text.to_string()), &path));
    }
    if let Some(max) = max.filter(|max| utf16_len(text) > *max) {
        return Err(too_long(max, &Js::Str(text.to_string()), &path));
    }
    Ok(Some(text.to_string()))
}

fn bool_field(map: &Map<String, Value>, key: &str, path: &Path) -> Decoded<Option<bool>> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(other) => Err(path.key(key).issue(format!(
            "Expected boolean | undefined, got {}",
            shown(other)
        ))),
    }
}

/// An optional literal: a string outside the set names only the literals, as Effect does.
fn literal_field(
    map: &Map<String, Value>,
    key: &str,
    allowed: &[&str],
    path: &Path,
) -> Decoded<Option<String>> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::String(s)) if allowed.contains(&s.as_str()) => Ok(Some(s.clone())),
        Some(Value::String(s)) => Err(path.key(key).issue(format!(
            "Expected {}, got {}",
            literal_union(allowed),
            Value::from(s.as_str())
        ))),
        Some(other) => Err(path.key(key).issue(format!(
            "Expected {} | undefined, got {}",
            literal_union(allowed),
            shown(other)
        ))),
    }
}

fn push_text(out: &mut Vec<(String, Js)>, key: &str, value: Option<String>) {
    if let Some(value) = value {
        out.push((key.to_string(), Js::Str(value)));
    }
}

fn push_bool(out: &mut Vec<(String, Js)>, key: &str, value: Option<bool>) {
    if let Some(value) = value {
        out.push((key.to_string(), Js::Bool(value)));
    }
}

// ---------------------------------------------------------------------------------------------
// ModelSelection
// ---------------------------------------------------------------------------------------------

/// TypeScript `inferProviderFromInstanceId`.
fn provider_from_instance(instance_id: &str) -> Option<&'static str> {
    if let Some(kind) = PROVIDER_KINDS.iter().find(|k| **k == instance_id) {
        return Some(kind);
    }
    let lower = instance_id.to_lowercase();
    let starts = |prefixes: &[&str]| prefixes.iter().any(|p| lower.starts_with(p));
    Some(if starts(&["claude"]) {
        "claudeAgent"
    } else if starts(&["codex"]) {
        "codex"
    } else if starts(&["cursor"]) {
        "cursor"
    } else if starts(&["antigravity", "gemini"]) {
        "antigravity"
    } else if starts(&["grok"]) {
        "grok"
    } else if starts(&["droid"]) {
        "droid"
    } else if starts(&["kilo", "opencode", "open_code"]) {
        "opencode"
    } else if starts(&["omp"]) {
        "omp"
    } else if starts(&["pi"]) {
        "pi"
    } else if starts(&["devin"]) {
        "devin"
    } else {
        return None;
    })
}

/// TypeScript `inferProviderFromModel`.
fn provider_from_model(model: &str) -> &'static str {
    let lower = model.to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| lower.contains(n));
    if has(&["claude", "sonnet", "opus", "haiku"]) {
        "claudeAgent"
    } else if has(&["gemini", "antigravity"]) {
        "antigravity"
    } else if has(&["grok"]) {
        "grok"
    } else if has(&["droid"]) {
        "droid"
    } else if has(&["devin"]) {
        "devin"
    } else if has(&["opencode", "open_code", "kilo"]) {
        "opencode"
    } else if has(&["cursor"]) {
        "cursor"
    } else if lower.starts_with("pi/") || lower.contains("/pi/") {
        "pi"
    } else {
        "codex"
    }
}

/// TypeScript `inferProviderForModelSelection`, defaulting to Codex.
fn infer_provider(raw: &Map<String, Value>) -> &'static str {
    if let Some(provider) = raw.get("provider").and_then(Value::as_str) {
        if let Some(kind) = PROVIDER_KINDS.iter().find(|k| **k == provider) {
            return kind;
        }
        // TypeScript `LEGACY_PROVIDER_MIGRATIONS`.
        match provider {
            "gemini" => return "antigravity",
            "kilo" => return "opencode",
            _ => {}
        }
    }
    if let Some(kind) = raw
        .get("instanceId")
        .and_then(Value::as_str)
        .and_then(provider_from_instance)
    {
        return kind;
    }
    raw.get("model")
        .and_then(Value::as_str)
        .map_or("codex", provider_from_model)
}

/// TypeScript `defaultModelForProvider`.
fn default_model(provider: &str) -> &'static str {
    if provider == "omp" {
        return "";
    }
    crate::rpc::features::flow_fallback_model(provider).unwrap_or("")
}

enum OptionKind {
    Text,
    Plain,
    Bool,
    Literal(Vec<String>),
}

fn literal_options(provider: &str, extra: Option<&str>) -> Vec<String> {
    let mut values: Vec<String> = super::model_capabilities::contract_efforts(provider)
        .iter()
        .filter_map(|v| v.as_str().map(ToString::to_string))
        .collect();
    values.extend(extra.map(ToString::to_string));
    values
}

/// Each provider's option fields, in schema order.
type OptionTable = Vec<(&'static str, Vec<(&'static str, OptionKind)>)>;

/// The option fields each provider's `*ModelOptions` struct declares, in schema order.
fn option_fields(provider: &str) -> &'static [(&'static str, OptionKind)] {
    use std::sync::OnceLock;
    static TABLE: OnceLock<OptionTable> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        use OptionKind::{Bool, Literal, Plain, Text};
        vec![
            ("codex", vec![("reasoningEffort", Text), ("fastMode", Bool)]),
            (
                "claudeAgent",
                vec![
                    ("thinking", Bool),
                    (
                        "effort",
                        Literal(literal_options(
                            "claudeAgent",
                            Some(super::model_capabilities::AUTO_EFFORT_VALUE),
                        )),
                    ),
                    ("fastMode", Bool),
                    ("autoCompactWindow", Plain),
                    ("contextWindow", Plain),
                ],
            ),
            (
                "antigravity",
                vec![("reasoningEffort", Text), ("fastMode", Bool)],
            ),
            ("opencode", vec![("variant", Text), ("agent", Text)]),
            (
                "pi",
                vec![("thinkingLevel", Literal(literal_options("pi", None)))],
            ),
            (
                "omp",
                vec![("thinkingLevel", Literal(literal_options("omp", None)))],
            ),
            (
                "cursor",
                vec![
                    ("reasoningEffort", Text),
                    ("fastMode", Bool),
                    ("thinking", Bool),
                    ("contextWindow", Plain),
                ],
            ),
            (
                "grok",
                vec![("reasoningEffort", Literal(literal_options("grok", None)))],
            ),
            ("droid", vec![("reasoningEffort", Text)]),
            (
                "devin",
                vec![
                    ("reasoningEffort", Text),
                    ("fastMode", Bool),
                    ("thinking", Bool),
                    ("contextWindow", Text),
                    ("modelVariant", Text),
                ],
            ),
        ]
    });
    table
        .iter()
        .find(|(p, _)| *p == provider)
        .map_or(&[], |(_, fields)| fields.as_slice())
}

fn decode_options(provider: &str, value: &Value, path: &Path) -> Decoded<Js> {
    let Some(map) = value.as_object() else {
        return Err(path.issue(format!("Expected object | undefined, got {}", shown(value))));
    };
    let fields = option_fields(provider);
    let names: Vec<&str> = fields.iter().map(|(name, _)| *name).collect();
    excess_key(map, &names, path)?;
    let mut out = Vec::new();
    for (name, kind) in fields {
        match kind {
            OptionKind::Text => push_text(
                &mut out,
                name,
                text_field(map, name, path, false, true, 1, None)?,
            ),
            OptionKind::Plain => push_text(
                &mut out,
                name,
                text_field(map, name, path, false, false, 0, None)?,
            ),
            OptionKind::Bool => push_bool(&mut out, name, bool_field(map, name, path)?),
            OptionKind::Literal(allowed) => {
                let allowed: Vec<&str> = allowed.iter().map(String::as_str).collect();
                push_text(&mut out, name, literal_field(map, name, &allowed, path)?);
            }
        }
    }
    Ok(Js::Obj(out))
}

/// TypeScript `ModelSelection` decoding: infers the provider, fills the model and instance,
/// then checks the provider's own struct.
fn decode_model_selection(value: &Value, path: &Path) -> Decoded<Js> {
    let Some(raw) = value.as_object() else {
        return Err(path.issue(format!("Expected object, got {}", shown(value))));
    };
    excess_key(raw, TARGET_KEYS, path)?;
    let provider = infer_provider(raw);
    let model = match raw.get("model").and_then(Value::as_str) {
        Some(model) if !js_trim(model).is_empty() => model.to_string(),
        _ => default_model(provider).to_string(),
    };
    let instance_id = match raw.get("instanceId").and_then(Value::as_str) {
        Some(id) if !js_trim(id).is_empty() => js_trim(id).to_string(),
        _ => provider.to_string(),
    };
    if provider != "claudeAgent" && raw.contains_key("supportsAutoMode") {
        return Err(path.key("supportsAutoMode").issue(format!(
            "Unexpected key with value {}",
            shown(&raw["supportsAutoMode"])
        )));
    }
    let instance_path = path.key("instanceId");
    if utf16_len(&instance_id) > PROVIDER_SLUG_MAX_CHARS {
        return Err(too_long(
            PROVIDER_SLUG_MAX_CHARS,
            &Js::Str(instance_id),
            &instance_path,
        ));
    }
    let mut chars = instance_id.chars();
    let slug_ok = chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !slug_ok {
        return Err(instance_path.issue(format!(
            "Expected a string matching the RegExp ^[A-Za-z][A-Za-z0-9_-]*$, got {}",
            Value::from(instance_id.as_str())
        )));
    }
    let model = js_trim(&model).to_string();
    if model.is_empty() {
        return Err(too_short(&Js::Str(model), &path.key("model")));
    }
    let mut out = vec![
        ("provider".to_string(), Js::Str(provider.to_string())),
        ("instanceId".to_string(), Js::Str(instance_id)),
        ("model".to_string(), Js::Str(model)),
    ];
    if let Some(options) = raw.get("options") {
        out.push((
            "options".to_string(),
            decode_options(provider, options, &path.key("options"))?,
        ));
    }
    if provider == "claudeAgent" {
        push_bool(
            &mut out,
            "supportsAutoMode",
            bool_field(raw, "supportsAutoMode", path)?,
        );
    }
    Ok(Js::Obj(out))
}

// ---------------------------------------------------------------------------------------------
// SaintCreateThreadsInput
// ---------------------------------------------------------------------------------------------

fn decode_context_ids(map: &Map<String, Value>, path: &Path) -> Decoded<Option<Js>> {
    let path = path.key("contextMessageIds");
    let Some(value) = map.get("contextMessageIds") else {
        return Ok(None);
    };
    let Some(items) = value.as_array() else {
        return Err(path.issue(format!("Expected array | undefined, got {}", shown(value))));
    };
    let mut ids = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let item_path = path.index(i);
        let Some(id) = item.as_str() else {
            return Err(item_path.issue(format!("Expected string, got {}", shown(item))));
        };
        if id.is_empty() {
            return Err(too_short(&Js::Str(String::new()), &item_path));
        }
        ids.push(Js::Str(id.to_string()));
    }
    let ids = Js::Arr(ids);
    if items.len() > MAX_CONTEXT_MESSAGES {
        return Err(too_long(MAX_CONTEXT_MESSAGES, &ids, &path));
    }
    Ok(Some(ids))
}

fn decode_spec(value: &Value, path: &Path) -> Decoded<Js> {
    let Some(map) = value.as_object() else {
        return Err(path.issue(format!("Expected object, got {}", shown(value))));
    };
    excess_key(map, SPEC_KEYS, path)?;
    let mut out = Vec::new();
    push_text(
        &mut out,
        "prompt",
        text_field(map, "prompt", path, true, false, 1, None)?,
    );
    if let Some(ids) = decode_context_ids(map, path)? {
        out.push(("contextMessageIds".to_string(), ids));
    }
    push_bool(
        &mut out,
        "notifyCreatorOnComplete",
        bool_field(map, "notifyCreatorOnComplete", path)?,
    );
    push_text(
        &mut out,
        "title",
        text_field(map, "title", path, false, false, 1, None)?,
    );
    let Some(target) = map.get("target") else {
        return Err(path.key("target").issue("Missing key"));
    };
    out.push((
        "target".to_string(),
        decode_model_selection(target, &path.key("target"))?,
    ));
    push_text(
        &mut out,
        "projectId",
        text_field(map, "projectId", path, false, true, 1, None)?,
    );
    push_text(
        &mut out,
        "environment",
        literal_field(map, "environment", &["local", "worktree"], path)?,
    );
    for key in ["baseRef", "baseBranch", "branchName"] {
        push_text(
            &mut out,
            key,
            text_field(map, key, path, false, false, 1, None)?,
        );
    }
    push_text(
        &mut out,
        "runtimeMode",
        literal_field(
            map,
            "runtimeMode",
            &["approval-required", "full-access"],
            path,
        )?,
    );
    push_bool(
        &mut out,
        "enableComputerControl",
        bool_field(map, "enableComputerControl", path)?,
    );
    push_text(
        &mut out,
        "taskKey",
        text_field(
            map,
            "taskKey",
            path,
            false,
            false,
            1,
            Some(MAX_TASK_KEY_CHARS),
        )?,
    );
    push_text(
        &mut out,
        "routingReason",
        text_field(
            map,
            "routingReason",
            path,
            false,
            false,
            0,
            Some(MAX_ROUTING_REASON_CHARS),
        )?,
    );
    Ok(Js::Obj(out))
}

fn decode(value: &Value) -> Decoded<Js> {
    let path = Path::default();
    let Some(map) = value.as_object() else {
        return Err(format!("Expected object, got {}", shown(value)));
    };
    excess_key(map, &["requestId", "threads"], &path)?;
    let request_id = text_field(
        map,
        "requestId",
        &path,
        true,
        false,
        1,
        Some(MAX_REQUEST_ID_CHARS),
    )?
    .unwrap_or_default();
    let threads_path = path.key("threads");
    let Some(threads) = map.get("threads") else {
        return Err(threads_path.issue("Missing key"));
    };
    let Some(items) = threads.as_array() else {
        return Err(threads_path.issue(format!("Expected array, got {}", shown(threads))));
    };
    let specs = items
        .iter()
        .enumerate()
        .map(|(i, item)| decode_spec(item, &threads_path.index(i)))
        .collect::<Decoded<Vec<_>>>()?;
    let specs = Js::Arr(specs);
    if items.is_empty() {
        return Err(too_short(&specs, &threads_path));
    }
    if items.len() > MAX_THREADS {
        return Err(too_long(MAX_THREADS, &specs, &threads_path));
    }
    Ok(Js::Obj(vec![
        ("requestId".to_string(), Js::Str(request_id)),
        ("threads".to_string(), specs),
    ]))
}

fn js_to_value(js: &Js) -> Value {
    match js {
        Js::Null => Value::Null,
        Js::Bool(b) => Value::Bool(*b),
        Js::Num(n) => json!(n),
        Js::Str(s) => Value::from(s.as_str()),
        Js::Arr(items) => Value::Array(items.iter().map(js_to_value).collect()),
        Js::Obj(entries) => Value::Object(
            entries
                .iter()
                .map(|(k, v)| (k.clone(), js_to_value(v)))
                .collect(),
        ),
    }
}

/// TypeScript `decodeCreateThreadsInput`.
pub(super) fn decode_create_threads_input(args: &Value) -> Result<Value, String> {
    decode(args)
        .map(|js| js_to_value(&js))
        .map_err(|issue| format!("Invalid Saint creation plan: {issue}"))
}

/// TypeScript `Schema.decodeUnknownEffect(HubWorkProgress)` on the `saint_hub_update_progress`
/// arguments, failing with the `SchemaError(...)` text the tool returns. Unknown step keys are
/// dropped, as the struct ignores excess properties.
pub(super) fn decode_hub_work_progress(args: &Value) -> Result<Value, String> {
    let mut progress = decode_progress(args)
        .map(|js| js_to_value(&js))
        .map_err(|issue| format!("SchemaError({issue})"))?;
    // A whole number, as JavaScript prints it.
    progress["revision"] = json!(progress["revision"].as_f64().unwrap_or_default() as u64);
    Ok(progress)
}

fn decode_progress(args: &Value) -> Decoded<Js> {
    let path = Path::default();
    let revision_path = path.key("revision");
    let revision = match args.get("expectedRevision") {
        None => return Err(revision_path.issue("Expected number, got undefined")),
        Some(Value::Number(n)) => {
            let value = n.as_f64().unwrap_or_default();
            if value.fract() != 0.0 {
                return Err(revision_path.issue(format!(
                    "Expected an integer, got {}",
                    shown(&args["expectedRevision"])
                )));
            }
            if value < 0.0 {
                return Err(revision_path.issue(format!(
                    "Expected a value greater than or equal to 0, got {}",
                    shown(&args["expectedRevision"])
                )));
            }
            value
        }
        Some(other) => {
            return Err(revision_path.issue(format!("Expected number, got {}", shown(other))))
        }
    };
    let steps_path = path.key("steps");
    let items = match args.get("steps") {
        None => return Err(steps_path.issue("Expected array, got undefined")),
        Some(Value::Array(items)) => items,
        Some(other) => {
            return Err(steps_path.issue(format!("Expected array, got {}", shown(other))))
        }
    };
    let mut steps = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let item_path = steps_path.index(i);
        let Some(map) = item.as_object() else {
            return Err(item_path.issue(format!("Expected object, got {}", shown(item))));
        };
        let id = text_field(map, "id", &item_path, true, true, 1, Some(128))?.unwrap_or_default();
        let text =
            text_field(map, "text", &item_path, true, true, 1, Some(1_000))?.unwrap_or_default();
        let status_path = item_path.key("status");
        let allowed = ["pending", "inProgress", "completed"];
        let status = match map.get("status") {
            None => return Err(status_path.issue("Missing key")),
            Some(Value::String(s)) if allowed.contains(&s.as_str()) => s.clone(),
            Some(Value::String(s)) => {
                return Err(status_path.issue(format!(
                    "Expected {}, got {}",
                    literal_union(&allowed),
                    Value::from(s.as_str())
                )))
            }
            Some(other) => {
                return Err(status_path.issue(format!(
                    "Expected {}, got {}",
                    literal_union(&allowed),
                    shown(other)
                )))
            }
        };
        steps.push(Js::Obj(vec![
            ("id".into(), Js::Str(id)),
            ("text".into(), Js::Str(text)),
            ("status".into(), Js::Str(status)),
        ]));
    }
    let steps = Js::Arr(steps);
    if items.len() > 32 {
        return Err(too_long(32, &steps, &steps_path));
    }
    let mut out = vec![
        ("revision".to_string(), Js::Num(revision)),
        ("steps".to_string(), steps),
    ];
    let summary = args.as_object().and_then(|map| {
        text_field(map, "summary", &path, false, false, 0, Some(2_000)).transpose()
    });
    if let Some(summary) = summary {
        out.push(("summary".to_string(), Js::Str(summary?)));
    }
    Ok(Js::Obj(out))
}

// ---------------------------------------------------------------------------------------------
// creationUtils.ts
// ---------------------------------------------------------------------------------------------

/// Where ICU's root collation puts a printable ASCII character at the primary level, as
/// `String.prototype.localeCompare` orders it in Node and Bun: punctuation, symbols, digits,
/// then letters with case folded together.
const ICU_ASCII_ORDER: &str =
    " _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$0123456789aAbBcCdDeEfFgGhHiIjJkKlLmMnNoOpPqQrRsStTuUvVwWxXyYzZ";

fn primary_weight(c: char) -> u32 {
    let folded = c.to_ascii_lowercase();
    match ICU_ASCII_ORDER.find(folded) {
        Some(i) => i as u32,
        // Outside printable ASCII: after it, by code point (keys here are identifiers).
        None => 0x100 + c as u32,
    }
}

/// `left.localeCompare(right)` for object keys: primary weights first, then lowercase before
/// uppercase at the first case difference, then code units.
fn locale_compare(left: &str, right: &str) -> std::cmp::Ordering {
    let primary = |s: &str| s.chars().map(primary_weight).collect::<Vec<_>>();
    primary(left)
        .cmp(&primary(right))
        .then_with(|| {
            let case = |s: &str| {
                s.chars()
                    .map(|c| c.is_ascii_uppercase())
                    .collect::<Vec<_>>()
            };
            case(left).cmp(&case(right))
        })
        .then_with(|| left.encode_utf16().cmp(right.encode_utf16()))
}

/// TypeScript `canonicalJson`: object keys sorted with `localeCompare`, numbers as JavaScript
/// prints them.
pub(super) fn canonical_json(value: &Value) -> String {
    match value {
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(canonical_json)
                .collect::<Vec<_>>()
                .join(",")
        ),
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|a, b| locale_compare(a.0, b.0));
            let body: Vec<String> = entries
                .into_iter()
                .map(|(k, v)| format!("{}:{}", Value::from(k.as_str()), canonical_json(v)))
                .collect();
            format!("{{{}}}", body.join(","))
        }
        Value::Number(n) if !n.is_i64() && !n.is_u64() => {
            super::inline_visual_spec::js_number(n.as_f64().unwrap_or(f64::NAN))
        }
        other => other.to_string(),
    }
}

/// TypeScript `stableGatewayDigest`.
pub(super) fn stable_gateway_digest(value: &Value, length: usize) -> String {
    let digest: String = Sha256::digest(canonical_json(value).as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    digest[..length.min(digest.len())].to_string()
}

/// TypeScript `makeAgentCreationIds`.
pub(super) fn agent_creation_ids(operation_id: &str, index: usize) -> Value {
    let id = stable_gateway_digest(&json!({ "operationId": operation_id, "index": index }), 32);
    json!({
        "threadId": format!("agent-{id}"),
        "threadCreateCommandId": format!("agent:{id}:thread-create"),
        "turnStartCommandId": format!("agent:{id}:turn-start"),
        "messageId": format!("agent:{id}:message"),
        "compensateCommandId": format!("agent:{id}:compensate-delete"),
    })
}

// ---------------------------------------------------------------------------------------------
// chatThreads.ts
// ---------------------------------------------------------------------------------------------

const GENERIC_CHAT_THREAD_TITLE: &str = "New thread";
const MAX_CHAT_THREAD_TITLE_LENGTH: usize = 60;
const MAX_CHAT_THREAD_TITLE_WORDS: usize = 6;

fn is_js_space(c: char) -> bool {
    c.is_whitespace() && c != '\u{85}' || c == '\u{feff}'
}

/// TypeScript `trimTitleToken`.
fn trim_title_token(token: &str) -> &str {
    token
        .trim_start_matches(|c: char| is_js_space(c) || "\"'`([{".contains(c))
        .trim_end_matches(|c: char| is_js_space(c) || "\"'`)]}:;,.!?".contains(c))
}

/// TypeScript `buildPromptThreadTitleFallback`.
pub(super) fn prompt_title_fallback(message: &str) -> String {
    let words: Vec<&str> = message
        .split(is_js_space)
        .filter(|w| !w.is_empty())
        .map(trim_title_token)
        .filter(|w| !w.is_empty())
        .take(MAX_CHAT_THREAD_TITLE_WORDS)
        .collect();
    if words.is_empty() {
        return GENERIC_CHAT_THREAD_TITLE.to_string();
    }
    let joined = words.join(" ");
    let units: Vec<u16> = joined.encode_utf16().collect();
    if units.len() <= MAX_CHAT_THREAD_TITLE_LENGTH {
        return joined;
    }
    // A pair cut in half loses its lone surrogate, which a Rust string cannot hold.
    format!(
        "{}...",
        String::from_utf16_lossy(&units[..MAX_CHAT_THREAD_TITLE_LENGTH])
            .trim_end_matches('\u{fffd}')
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creation_plans_decode_like_typescript() {
        let vectors: Value =
            serde_json::from_str(include_str!("creation_input.test.json")).unwrap();
        for vector in vectors["decode"].as_array().unwrap() {
            let actual = decode_create_threads_input(&vector["input"]);
            match vector.get("error") {
                Some(error) => assert_eq!(
                    actual.as_ref().err().map(String::as_str),
                    error.as_str(),
                    "input {}",
                    vector["input"]
                ),
                None => assert_eq!(
                    actual.as_ref().ok(),
                    Some(&vector["ok"]),
                    "input {}",
                    vector["input"]
                ),
            }
        }
    }

    #[test]
    fn digests_and_titles_match_typescript() {
        let vectors: Value =
            serde_json::from_str(include_str!("creation_input.test.json")).unwrap();
        for case in vectors["canonical"].as_array().unwrap() {
            assert_eq!(
                canonical_json(&case["value"]),
                case["canonical"],
                "{}",
                case["value"]
            );
            assert_eq!(
                stable_gateway_digest(&case["value"], 64),
                case["digest"],
                "{}",
                case["value"]
            );
        }
        for case in vectors["ids"].as_array().unwrap() {
            assert_eq!(
                agent_creation_ids(
                    case["operationId"].as_str().unwrap(),
                    case["index"].as_u64().unwrap() as usize
                ),
                case["ids"]
            );
        }
        for case in vectors["titles"].as_array().unwrap() {
            assert_eq!(
                prompt_title_fallback(case["prompt"].as_str().unwrap()),
                case["title"],
                "{}",
                case["prompt"]
            );
        }
    }

    #[test]
    fn hub_progress_decodes_like_typescript() {
        let cases: Value =
            serde_json::from_str(include_str!("hub_work_progress.test.json")).unwrap();
        for case in cases.as_array().unwrap() {
            let actual = decode_hub_work_progress(&case["args"]);
            match case.get("ok") {
                Some(ok) => assert_eq!(actual.as_ref(), Ok(ok), "{}", case["args"]),
                None => assert_eq!(
                    actual.as_ref().err().map(String::as_str),
                    case["error"].as_str(),
                    "{}",
                    case["args"]
                ),
            }
        }
    }
}
