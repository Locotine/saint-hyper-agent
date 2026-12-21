//! Decodes the `saint_project_*` tool arguments through the `@saint/contracts` project agent
//! input schemas, as TypeScript `projectAgentTools.ts` does with `Schema.decodeUnknownSync`.
//! A failure carries Effect's first issue, and unknown keys are dropped.

use serde_json::{Map, Value};

use super::creation_input::{text_field, Path};
use super::inline_visual_spec::{js_number, shown};

/// One field of a project agent input struct, in schema order.
#[derive(Clone, Copy)]
pub(super) enum Field {
    /// `TrimmedNonEmptyString` with an optional `isMaxLength`.
    Text {
        key: &'static str,
        required: bool,
        max: Option<usize>,
    },
    /// `Schema.String` with `isMaxLength` (no trim, may be empty).
    RawText { key: &'static str, max: usize },
    /// An integer field: `PositiveInt` or `NonNegativeInt`, optionally capped, optionally with a
    /// decoding default.
    Int {
        key: &'static str,
        min: i64,
        max: Option<i64>,
        default: Option<i64>,
    },
    /// An optional boolean with a decoding default.
    Bool { key: &'static str, default: bool },
    /// An optional literal union with a decoding default.
    Literal {
        key: &'static str,
        allowed: &'static [&'static str],
        default: &'static str,
    },
    /// `Schema.Array(ProjectDocumentSource)` defaulting to `[]`.
    Sources { key: &'static str },
}

const fn text(key: &'static str) -> Field {
    Field::Text {
        key,
        required: true,
        max: None,
    }
}

const fn text_max(key: &'static str, max: usize) -> Field {
    Field::Text {
        key,
        required: true,
        max: Some(max),
    }
}

const fn opt_text(key: &'static str) -> Field {
    Field::Text {
        key,
        required: false,
        max: None,
    }
}

const fn opt_text_max(key: &'static str, max: usize) -> Field {
    Field::Text {
        key,
        required: false,
        max: Some(max),
    }
}

/// `ProjectAgentRequestId`.
const REQUEST_ID: Field = text_max("requestId", 256);
/// `ProjectDocumentLogicalPath`.
const LOGICAL_PATH: Field = text_max("logicalPath", 512);
/// `PROJECT_AGENT_DOCUMENT_MAX_BYTES`.
const DOCUMENT_MAX: usize = 256 * 1024;
/// `PROJECT_AGENT_LIST_PAGE_MAX`.
const LIST_PAGE_MAX: i64 = 100;
/// `ProjectEvidenceKind`.
const EVIDENCE_KINDS: &[&str] = &["message", "document", "artifact", "test", "decision"];

pub(super) const GET_OVERVIEW: &[Field] = &[text("projectId")];
pub(super) const LIST_THREADS: &[Field] = &[text("projectId")];
pub(super) const LIST_TASKS: &[Field] = &[
    text("projectId"),
    opt_text("goalId"),
    opt_text("cursor"),
    Field::Int {
        key: "limit",
        min: 1,
        max: Some(LIST_PAGE_MAX),
        default: Some(50),
    },
    Field::Bool {
        key: "includeArchived",
        default: false,
    },
];
pub(super) const READ_DOCUMENT: &[Field] = &[
    text("projectId"),
    LOGICAL_PATH,
    Field::Int {
        key: "revision",
        min: 1,
        max: None,
        default: None,
    },
];
pub(super) const WRITE_DOCUMENT: &[Field] = &[
    REQUEST_ID,
    text("projectId"),
    LOGICAL_PATH,
    Field::Int {
        key: "expectedRevision",
        min: 0,
        max: None,
        default: None,
    },
    Field::RawText {
        key: "content",
        max: DOCUMENT_MAX,
    },
    Field::Sources { key: "sources" },
    Field::Bool {
        key: "importExternal",
        default: false,
    },
];
pub(super) const REPORT_RESULT: &[Field] = &[
    REQUEST_ID,
    text("projectId"),
    text("taskId"),
    opt_text("attemptId"),
    text_max("summary", 8_000),
    Field::Literal {
        key: "evidenceKind",
        allowed: EVIDENCE_KINDS,
        default: "message",
    },
];
pub(super) const REMEMBER: &[Field] = &[
    REQUEST_ID,
    text("projectId"),
    text_max("note", 4_000),
    opt_text_max("title", 160),
];
pub(super) const FORGET: &[Field] = &[REQUEST_ID, text("projectId"), text("path")];
pub(super) const LINK_REPOSITORY: &[Field] = &[
    REQUEST_ID,
    text("projectId"),
    opt_text("linkedProjectId"),
    opt_text("workspacePath"),
];
pub(super) const LIBRARY_LIST: &[Field] = &[text("projectId"), opt_text("relativePath")];
pub(super) const LIBRARY_ADD: &[Field] = &[
    REQUEST_ID,
    text("projectId"),
    text_max("sourcePath", 4_096),
    opt_text_max("destinationPath", 4_096),
];

/// `ProjectDocumentSource`.
const SOURCE: &[Field] = &[
    opt_text("threadId"),
    opt_text("messageId"),
    opt_text("turnId"),
    opt_text_max("path", 512),
];

/// TypeScript `decodeInput(schema, args)`: the decoded input, or `Invalid tool input: …`.
pub(super) fn decode(fields: &[Field], args: &Value) -> Result<Value, String> {
    decode_struct(fields, args, &Path::default())
        .map(Value::Object)
        .map_err(|issue| format!("Invalid tool input: {issue}"))
}

fn optional_expected(base: &str, defaulted: bool) -> String {
    if defaulted {
        format!("{base} | undefined | undefined")
    } else {
        format!("{base} | undefined")
    }
}

fn decode_struct(
    fields: &[Field],
    value: &Value,
    path: &Path,
) -> Result<Map<String, Value>, String> {
    let Some(map) = value.as_object() else {
        return Err(path.issue(format!("Expected object, got {}", shown(value))));
    };
    let mut out = Map::new();
    for field in fields {
        match *field {
            Field::Text { key, required, max } => {
                if let Some(text) = text_field(map, key, path, required, true, 1, max)? {
                    out.insert(key.into(), Value::String(text));
                }
            }
            Field::RawText { key, max } => {
                if let Some(text) = text_field(map, key, path, true, false, 0, Some(max))? {
                    out.insert(key.into(), Value::String(text));
                }
            }
            Field::Int {
                key,
                min,
                max,
                default,
            } => {
                let at = path.key(key);
                match map.get(key) {
                    None => {
                        if let Some(default) = default {
                            out.insert(key.into(), Value::from(default));
                        }
                    }
                    Some(Value::Number(number)) => {
                        let n = number.as_f64().unwrap_or(f64::NAN);
                        if n.fract() != 0.0 {
                            return Err(
                                at.issue(format!("Expected an integer, got {}", js_number(n)))
                            );
                        }
                        if n < min as f64 {
                            return Err(at.issue(format!(
                                "Expected a value greater than or equal to {min}, got {}",
                                js_number(n)
                            )));
                        }
                        if let Some(max) = max.filter(|max| n > *max as f64) {
                            return Err(at.issue(format!(
                                "Expected a value less than or equal to {max}, got {}",
                                js_number(n)
                            )));
                        }
                        out.insert(key.into(), Value::from(n as i64));
                    }
                    Some(other) => {
                        return Err(at.issue(format!(
                            "Expected {}, got {}",
                            optional_expected("number", default.is_some()),
                            shown(other)
                        )))
                    }
                }
            }
            Field::Bool { key, default } => match map.get(key) {
                None => {
                    out.insert(key.into(), Value::Bool(default));
                }
                Some(Value::Bool(b)) => {
                    out.insert(key.into(), Value::Bool(*b));
                }
                Some(other) => {
                    return Err(path.key(key).issue(format!(
                        "Expected {}, got {}",
                        optional_expected("boolean", true),
                        shown(other)
                    )))
                }
            },
            Field::Literal {
                key,
                allowed,
                default,
            } => {
                let union = allowed
                    .iter()
                    .map(|a| Value::from(*a).to_string())
                    .collect::<Vec<_>>()
                    .join(" | ");
                match map.get(key) {
                    None => {
                        out.insert(key.into(), Value::from(default));
                    }
                    Some(Value::String(s)) if allowed.contains(&s.as_str()) => {
                        out.insert(key.into(), Value::from(s.as_str()));
                    }
                    Some(Value::String(s)) => {
                        return Err(path
                            .key(key)
                            .issue(format!("Expected {union}, got {}", Value::from(s.as_str()))))
                    }
                    Some(other) => {
                        return Err(path.key(key).issue(format!(
                            "Expected {}, got {}",
                            optional_expected(&union, true),
                            shown(other)
                        )))
                    }
                }
            }
            Field::Sources { key } => {
                let at = path.key(key);
                match map.get(key) {
                    None => {
                        out.insert(key.into(), Value::Array(Vec::new()));
                    }
                    Some(Value::Array(items)) => {
                        let mut sources = Vec::with_capacity(items.len());
                        for (i, item) in items.iter().enumerate() {
                            sources.push(Value::Object(decode_struct(SOURCE, item, &at.index(i))?));
                        }
                        out.insert(key.into(), Value::Array(sources));
                    }
                    Some(other) => {
                        return Err(at.issue(format!(
                            "Expected {}, got {}",
                            optional_expected("array", true),
                            shown(other)
                        )))
                    }
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema(name: &str) -> &'static [Field] {
        match name {
            "overview" => GET_OVERVIEW,
            "listTasks" => LIST_TASKS,
            "readDocument" => READ_DOCUMENT,
            "writeDocument" => WRITE_DOCUMENT,
            "reportResult" => REPORT_RESULT,
            "remember" => REMEMBER,
            "forget" => FORGET,
            "linkRepository" => LINK_REPOSITORY,
            "libraryList" => LIBRARY_LIST,
            "libraryAdd" => LIBRARY_ADD,
            "listThreads" => LIST_THREADS,
            other => panic!("no schema {other}"),
        }
    }

    /// Vectors from TypeScript `Schema.decodeUnknownSync` on the contract schemas.
    #[test]
    fn inputs_decode_like_typescript() {
        let vectors: Vec<Value> =
            serde_json::from_str(include_str!("project_agent_input.test.json")).unwrap();
        assert!(vectors.len() > 60);
        for vector in vectors {
            let actual = decode(schema(vector["name"].as_str().unwrap()), &vector["input"]);
            match vector.get("error") {
                Some(error) => assert_eq!(
                    actual.as_ref().err().map(String::as_str),
                    error.as_str(),
                    "{} {}",
                    vector["name"],
                    vector["input"]
                ),
                None => assert_eq!(
                    actual.as_ref().ok(),
                    Some(&vector["ok"]),
                    "{} {}",
                    vector["name"],
                    vector["input"]
                ),
            }
        }
    }
}
