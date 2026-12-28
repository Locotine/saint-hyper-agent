// FILE: structured.rs
// Purpose: RFC 6901 JSON Pointer surgical format-preserving patcher for JSON/JSONC
//          (`jsonc-parser` AST byte ranges) and TOML (`toml_edit`).
// Layer: Native Fast Tools subsystem

use jsonc_parser::ast::{Array, Object, Value as JsoncValue};
use jsonc_parser::common::Ranged;
use jsonc_parser::{parse_to_ast, CollectOptions, ParseOptions};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::path::Path;
use toml_edit::{DocumentMut, InlineTable, Item, Table, Value as TomlValue};

use super::hashline::compute_file_etag;
use super::paths::{lock_workspace_writes, read_workspace_text_file, write_workspace_file_atomic};
use super::{FastToolsError, FAST_TOOLS_MAX_STRUCTURED_OPS};

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FastToolsStructuredOpInput {
    pub op: String,
    pub pointer: String,
    #[serde(default)]
    pub value: Option<JsonValue>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FastToolsPatchStructuredRequest {
    pub cwd: String,
    pub path: String,
    pub etag: Option<String>,
    pub format: Option<String>,
    pub ops: Vec<FastToolsStructuredOpInput>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FastToolsStructuredChange {
    pub pointer: String,
    pub op: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_value: Option<JsonValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_value: Option<JsonValue>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum FastToolsPatchStructuredResponse {
    Applied {
        ok: bool,
        path: String,
        format: String,
        #[serde(rename = "previousEtag")]
        previous_etag: String,
        #[serde(rename = "newEtag")]
        new_etag: String,
        changes: Vec<FastToolsStructuredChange>,
    },
    Stale {
        ok: bool,
        stale: bool,
        path: String,
        #[serde(rename = "currentEtag")]
        current_etag: String,
        reason: String,
    },
}

fn detect_format(file_path: &str, explicit: Option<&str>) -> Result<&'static str, FastToolsError> {
    if let Some(fmt) = explicit {
        return match fmt {
            "json" => Ok("json"),
            "jsonc" => Ok("jsonc"),
            "toml" => Ok("toml"),
            other => Err(FastToolsError::new(
                "invalid_input",
                format!("Unsupported structured format \"{other}\"."),
            )),
        };
    }
    let path = Path::new(file_path);
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("toml") => Ok("toml"),
        Some("jsonc") => Ok("jsonc"),
        Some("json") => {
            let base = path
                .file_name()
                .and_then(|s| s.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if base.starts_with("tsconfig") || base.starts_with("jsconfig") {
                Ok("jsonc")
            } else {
                Ok("json")
            }
        }
        _ => Err(FastToolsError::new(
            "invalid_input",
            format!(
                "Cannot infer structured format for \"{file_path}\"; pass format: \"json\" | \"jsonc\" | \"toml\"."
            ),
        )),
    }
}

fn parse_json_pointer(pointer: &str) -> Result<Vec<String>, FastToolsError> {
    if pointer.is_empty() {
        return Ok(Vec::new());
    }
    let Some(rest) = pointer.strip_prefix('/') else {
        return Err(FastToolsError::new(
            "invalid_input",
            format!("JSON Pointer \"{pointer}\" must be empty or start with \"/\"."),
        ));
    };
    Ok(rest
        .split('/')
        .map(|seg| seg.replace("~1", "/").replace("~0", "~"))
        .collect())
}

fn jsonc_value_to_serde(value: &JsoncValue<'_>) -> JsonValue {
    match value {
        JsoncValue::StringLit(s) => JsonValue::String(s.value.to_string()),
        JsoncValue::NumberLit(n) => serde_json::from_str(n.value).unwrap_or(JsonValue::Null),
        JsoncValue::BooleanLit(b) => JsonValue::Bool(b.value),
        JsoncValue::NullKeyword(_) => JsonValue::Null,
        JsoncValue::Array(arr) => {
            JsonValue::Array(arr.elements.iter().map(jsonc_value_to_serde).collect())
        }
        JsoncValue::Object(obj) => {
            let mut map = serde_json::Map::new();
            for prop in &obj.properties {
                let key = prop.name.as_str().to_string();
                map.insert(key, jsonc_value_to_serde(&prop.value));
            }
            JsonValue::Object(map)
        }
    }
}

fn detect_indent_unit(text: &str) -> String {
    for line in text.lines().skip(1) {
        let trimmed = line.trim_start_matches([' ', '\t']);
        if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with("/*") {
            continue;
        }
        let indent_len = line.len() - trimmed.len();
        if indent_len > 0 {
            let indent = &line[..indent_len];
            return if indent.starts_with('\t') {
                "\t".to_string()
            } else {
                indent.to_string()
            };
        }
    }
    "  ".to_string()
}

fn detect_line_indent_at(text: &str, offset: usize) -> String {
    let clamped = offset.min(text.len());
    let line_start = text[..clamped].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let mut end = line_start;
    let bytes = text.as_bytes();
    while end < bytes.len() && (bytes[end] == b' ' || bytes[end] == b'\t') {
        end += 1;
    }
    text[line_start..end].to_string()
}

fn format_json_pretty(value: &JsonValue, indent_unit: &str) -> Result<String, FastToolsError> {
    let mut buf = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(indent_unit.as_bytes());
    let mut serializer = serde_json::Serializer::with_formatter(&mut buf, formatter);
    value
        .serialize(&mut serializer)
        .map_err(|err| FastToolsError::new("invalid_input", format!("Cannot serialize value: {err}")))?;
    String::from_utf8(buf)
        .map_err(|err| FastToolsError::new("internal", format!("Invalid UTF-8 JSON output: {err}")))
}

fn format_json_value_at_indent(
    value: &JsonValue,
    base_indent: &str,
    indent_unit: &str,
    eol: &str,
) -> Result<String, FastToolsError> {
    let pretty = format_json_pretty(value, indent_unit)?;
    if !pretty.contains('\n') {
        return Ok(pretty);
    }
    let lines: Vec<String> = pretty
        .split('\n')
        .enumerate()
        .map(|(i, line)| {
            if i == 0 {
                line.to_string()
            } else {
                format!("{base_indent}{line}")
            }
        })
        .collect();
    Ok(lines.join(eol))
}

fn find_next_comma(text: &str, from: usize, limit: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = from;
    while i < limit && i < bytes.len() {
        match bytes[i] {
            b',' => return Some(i),
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                i += 2;
                while i < limit && i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                if let Some(rel_close) = text[i + 2..].find("*/") {
                    i = i + 2 + rel_close + 2;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    None
}

fn find_prev_comma(text: &str, before: usize, floor: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = before;
    while i > floor {
        i -= 1;
        match bytes[i] {
            b',' => return Some(i),
            b' ' | b'\t' | b'\r' | b'\n' => continue,
            _ => break,
        }
    }
    None
}

fn expand_to_full_line_removal(text: &str, start: usize, end: usize) -> (usize, usize) {
    let line_start = text[..start].rfind('\n').map(|i| i + 1).unwrap_or(0);
    if text[line_start..start].bytes().all(|b| b == b' ' || b == b'\t') {
        let bytes = text.as_bytes();
        let mut trailing = end;
        while trailing < bytes.len() && (bytes[trailing] == b' ' || bytes[trailing] == b'\t') {
            trailing += 1;
        }
        if trailing + 1 < bytes.len() && bytes[trailing] == b'\r' && bytes[trailing + 1] == b'\n' {
            return (line_start, trailing + 2);
        }
        if trailing < bytes.len() && bytes[trailing] == b'\n' {
            return (line_start, trailing + 1);
        }
    }
    (start, end)
}

fn apply_single_jsonc_op(
    text: &str,
    allow_comments: bool,
    op: &FastToolsStructuredOpInput,
    eol: &str,
) -> Result<(String, FastToolsStructuredChange), FastToolsError> {
    let tokens = parse_json_pointer(&op.pointer)?;
    let parse_opts = ParseOptions {
        allow_comments,
        allow_trailing_commas: allow_comments,
        allow_loose_object_property_names: false,
    };
    let ast = parse_to_ast(text, &CollectOptions::default(), &parse_opts)
    .map_err(|err| FastToolsError::new("parse_error", format!("Invalid JSON: {err}")))?;

    let root = ast.value.ok_or_else(|| {
        FastToolsError::new("parse_error", "JSON document is empty.")
    })?;

    let indent_unit = detect_indent_unit(text);

    if tokens.is_empty() {
        if op.op == "remove" {
            return Err(FastToolsError::new("invalid_input", "Cannot remove the root document."));
        }
        let val = op.value.clone().ok_or_else(|| {
            FastToolsError::new("invalid_input", "Missing value for set operation.")
        })?;
        let mut next = format_json_value_at_indent(&val, "", &indent_unit, eol)?;
        if text.ends_with('\n') {
            next.push_str(eol);
        }
        return Ok((
            next,
            FastToolsStructuredChange {
                pointer: op.pointer.clone(),
                op: "set".to_string(),
                previous_value: Some(jsonc_value_to_serde(&root)),
                new_value: Some(val),
            },
        ));
    }

    let mut parent: &JsoncValue<'_> = &root;
    for token in &tokens[..tokens.len() - 1] {
        match parent {
            JsoncValue::Object(obj) => {
                let prop = obj
                    .properties
                    .iter()
                    .find(|p| p.name.as_str() == token.as_str())
                    .ok_or_else(|| {
                        FastToolsError::new(
                            "pointer_not_found",
                            format!("Pointer parent segment \"{token}\" does not exist in \"{}\".", op.pointer),
                        )
                    })?;
                parent = &prop.value;
            }
            JsoncValue::Array(arr) => {
                let idx = token.parse::<usize>().map_err(|_| {
                    FastToolsError::new(
                        "pointer_not_found",
                        format!("Array index \"{token}\" out of bounds in \"{}\".", op.pointer),
                    )
                })?;
                parent = arr.elements.get(idx).ok_or_else(|| {
                    FastToolsError::new(
                        "pointer_not_found",
                        format!("Array index \"{token}\" out of bounds in \"{}\".", op.pointer),
                    )
                })?;
            }
            _ => {
                return Err(FastToolsError::new(
                    "pointer_not_found",
                    format!("Cannot traverse into scalar at \"{token}\" in \"{}\".", op.pointer),
                ));
            }
        }
    }

    let leaf = &tokens[tokens.len() - 1];

    match parent {
        JsoncValue::Object(obj) => {
            apply_jsonc_object_op(text, obj, leaf, op, &indent_unit, eol)
        }
        JsoncValue::Array(arr) => {
            apply_jsonc_array_op(text, arr, leaf, op, &indent_unit, eol)
        }
        _ => Err(FastToolsError::new(
            "invalid_input",
            format!("Cannot {} \"{}\" on a non-container value.", op.op, op.pointer),
        )),
    }
}

fn apply_jsonc_object_op(
    text: &str,
    obj: &Object<'_>,
    leaf: &str,
    op: &FastToolsStructuredOpInput,
    indent_unit: &str,
    eol: &str,
) -> Result<(String, FastToolsStructuredChange), FastToolsError> {
    let existing_idx = obj
        .properties
        .iter()
        .position(|p| p.name.as_str() == leaf);

    if op.op == "set" {
        let new_val = op.value.clone().ok_or_else(|| {
            FastToolsError::new("invalid_input", "Missing value for set operation.")
        })?;
        if let Some(idx) = existing_idx {
            let prop = &obj.properties[idx];
            let base_indent = detect_line_indent_at(text, prop.range.start);
            let formatted = format_json_value_at_indent(&new_val, &base_indent, indent_unit, eol)?;
            let val_range = prop.value.range();
            let mut next = String::with_capacity(text.len() + formatted.len());
            next.push_str(&text[..val_range.start]);
            next.push_str(&formatted);
            next.push_str(&text[val_range.end..]);
            return Ok((
                next,
                FastToolsStructuredChange {
                    pointer: op.pointer.clone(),
                    op: "set".to_string(),
                    previous_value: Some(jsonc_value_to_serde(&prop.value)),
                    new_value: Some(new_val),
                },
            ));
        }

        let obj_range = obj.range;
        let close_brace = obj_range.end - 1;
        let is_multiline = text[obj_range.start..obj_range.end].contains('\n');
        let parent_indent = detect_line_indent_at(text, obj_range.start);
        let child_indent = obj
            .properties
            .last()
            .map(|p| detect_line_indent_at(text, p.range.start))
            .unwrap_or_else(|| format!("{parent_indent}{indent_unit}"));
        let formatted_val = format_json_value_at_indent(
            &new_val,
            if is_multiline { &child_indent } else { "" },
            indent_unit,
            eol,
        )?;
        let key_json = serde_json::to_string(leaf).unwrap_or_else(|_| format!("\"{leaf}\""));
        let entry_text = format!("{key_json}: {formatted_val}");

        if obj.properties.is_empty() {
            let replacement = if is_multiline {
                format!("{{{eol}{child_indent}{entry_text}{eol}{parent_indent}}}")
            } else {
                format!("{{ {entry_text} }}")
            };
            let next = format!("{}{}{}", &text[..obj_range.start], replacement, &text[obj_range.end..]);
            return Ok((
                next,
                FastToolsStructuredChange {
                    pointer: op.pointer.clone(),
                    op: "set".to_string(),
                    previous_value: None,
                    new_value: Some(new_val),
                },
            ));
        }

        let last_prop = obj.properties.last().unwrap();
        let existing_comma = find_next_comma(text, last_prop.range.end, close_brace);
        let next = if is_multiline {
            if let Some(comma_pos) = existing_comma {
                let insert_pos = comma_pos + 1;
                format!(
                    "{}{eol}{child_indent}{entry_text},{}",
                    &text[..insert_pos],
                    &text[insert_pos..]
                )
            } else {
                format!(
                    "{},{eol}{child_indent}{entry_text}{}",
                    &text[..last_prop.range.end],
                    &text[last_prop.range.end..]
                )
            }
        } else {
            format!(
                "{}, {entry_text}{}",
                &text[..last_prop.range.end],
                &text[last_prop.range.end..]
            )
        };
        return Ok((
            next,
            FastToolsStructuredChange {
                pointer: op.pointer.clone(),
                op: "set".to_string(),
                previous_value: None,
                new_value: Some(new_val),
            },
        ));
    }

    // remove
    let idx = existing_idx.ok_or_else(|| {
        FastToolsError::new(
            "pointer_not_found",
            format!("Pointer \"{}\" does not exist to remove.", op.pointer),
        )
    })?;
    let prop = &obj.properties[idx];
    let next_comma = find_next_comma(text, prop.range.end, obj.range.end - 1);
    let mut remove_start = prop.range.start;
    let mut remove_end = prop.range.end;
    if let Some(comma_pos) = next_comma {
        remove_end = comma_pos + 1;
    } else if idx > 0 {
        let prev = &obj.properties[idx - 1];
        if let Some(prev_comma) = find_prev_comma(text, prop.range.start, prev.range.end) {
            remove_start = prev_comma;
        }
    }
    let (cut_start, cut_end) = if next_comma.is_some() {
        expand_to_full_line_removal(text, remove_start, remove_end)
    } else {
        (remove_start, remove_end)
    };
    let next = format!("{}{}", &text[..cut_start], &text[cut_end..]);
    Ok((
        next,
        FastToolsStructuredChange {
            pointer: op.pointer.clone(),
            op: "remove".to_string(),
            previous_value: Some(jsonc_value_to_serde(&prop.value)),
            new_value: None,
        },
    ))
}

fn apply_jsonc_array_op(
    text: &str,
    arr: &Array<'_>,
    leaf: &str,
    op: &FastToolsStructuredOpInput,
    indent_unit: &str,
    eol: &str,
) -> Result<(String, FastToolsStructuredChange), FastToolsError> {
    let arr_range = arr.range;
    let close_bracket = arr_range.end - 1;

    if op.op == "set" && leaf == "-" {
        let new_val = op.value.clone().ok_or_else(|| {
            FastToolsError::new("invalid_input", "Missing value for set operation.")
        })?;
        let is_multiline = text[arr_range.start..arr_range.end].contains('\n');
        let parent_indent = detect_line_indent_at(text, arr_range.start);
        let child_indent = arr
            .elements
            .last()
            .map(|e| detect_line_indent_at(text, e.range().start))
            .unwrap_or_else(|| format!("{parent_indent}{indent_unit}"));
        let formatted_val = format_json_value_at_indent(
            &new_val,
            if is_multiline { &child_indent } else { "" },
            indent_unit,
            eol,
        )?;
        if arr.elements.is_empty() {
            let replacement = if is_multiline {
                format!("[{eol}{child_indent}{formatted_val}{eol}{parent_indent}]")
            } else {
                format!("[{formatted_val}]")
            };
            let next = format!("{}{}{}", &text[..arr_range.start], replacement, &text[arr_range.end..]);
            return Ok((
                next,
                FastToolsStructuredChange {
                    pointer: op.pointer.clone(),
                    op: "set".to_string(),
                    previous_value: None,
                    new_value: Some(new_val),
                },
            ));
        }
        let last_item = arr.elements.last().unwrap();
        let existing_comma = find_next_comma(text, last_item.range().end, close_bracket);
        let (insert_pos, insert_text) = if is_multiline {
            if let Some(comma_pos) = existing_comma {
                (comma_pos + 1, format!("{eol}{child_indent}{formatted_val},"))
            } else {
                (last_item.range().end, format!(",{eol}{child_indent}{formatted_val}"))
            }
        } else {
            (last_item.range().end, format!(", {formatted_val}"))
        };
        let next = format!("{}{}{}", &text[..insert_pos], insert_text, &text[insert_pos..]);
        return Ok((
            next,
            FastToolsStructuredChange {
                pointer: op.pointer.clone(),
                op: "set".to_string(),
                previous_value: None,
                new_value: Some(new_val),
            },
        ));
    }

    let idx = leaf.parse::<usize>().map_err(|_| {
        FastToolsError::new(
            "pointer_not_found",
            format!("Array index \"{leaf}\" out of bounds in \"{}\".", op.pointer),
        )
    })?;
    let target = arr.elements.get(idx).ok_or_else(|| {
        FastToolsError::new(
            "pointer_not_found",
            format!("Array index \"{leaf}\" out of bounds in \"{}\".", op.pointer),
        )
    })?;
    let target_range = target.range();

    if op.op == "set" {
        let new_val = op.value.clone().ok_or_else(|| {
            FastToolsError::new("invalid_input", "Missing value for set operation.")
        })?;
        let item_indent = detect_line_indent_at(text, target_range.start);
        let formatted = format_json_value_at_indent(&new_val, &item_indent, indent_unit, eol)?;
        let next = format!(
            "{}{}{}",
            &text[..target_range.start],
            formatted,
            &text[target_range.end..]
        );
        return Ok((
            next,
            FastToolsStructuredChange {
                pointer: op.pointer.clone(),
                op: "set".to_string(),
                previous_value: Some(jsonc_value_to_serde(target)),
                new_value: Some(new_val),
            },
        ));
    }

    let next_comma = find_next_comma(text, target_range.end, close_bracket);
    let mut remove_start = target_range.start;
    let mut remove_end = target_range.end;
    if let Some(comma_pos) = next_comma {
        remove_end = comma_pos + 1;
    } else if idx > 0 {
        let prev = &arr.elements[idx - 1];
        if let Some(prev_comma) = find_prev_comma(text, target_range.start, prev.range().end) {
            remove_start = prev_comma;
        }
    }
    let (cut_start, cut_end) = if next_comma.is_some() {
        expand_to_full_line_removal(text, remove_start, remove_end)
    } else {
        (remove_start, remove_end)
    };
    let next = format!("{}{}", &text[..cut_start], &text[cut_end..]);
    Ok((
        next,
        FastToolsStructuredChange {
            pointer: op.pointer.clone(),
            op: "remove".to_string(),
            previous_value: Some(jsonc_value_to_serde(target)),
            new_value: None,
        },
    ))
}

// ---------------------------------------------------------------------------
// Format-preserving TOML via `toml_edit`
// ---------------------------------------------------------------------------

fn json_to_toml_value(val: &JsonValue) -> Result<TomlValue, FastToolsError> {
    match val {
        JsonValue::String(s) => Ok(TomlValue::from(s.as_str())),
        JsonValue::Bool(b) => Ok(TomlValue::from(*b)),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(TomlValue::from(i))
            } else if let Some(f) = n.as_f64() {
                Ok(TomlValue::from(f))
            } else {
                Err(FastToolsError::new("invalid_input", "Unsupported TOML numeric value."))
            }
        }
        JsonValue::Array(arr) => {
            let mut out = toml_edit::Array::new();
            for item in arr {
                out.push(json_to_toml_value(item)?);
            }
            Ok(TomlValue::Array(out))
        }
        JsonValue::Object(map) => {
            let mut tbl = InlineTable::new();
            for (k, v) in map {
                tbl.insert(k, json_to_toml_value(v)?);
            }
            Ok(TomlValue::InlineTable(tbl))
        }
        JsonValue::Null => Err(FastToolsError::new(
            "invalid_input",
            "TOML does not support null values.",
        )),
    }
}

fn toml_item_to_json(item: &Item) -> Option<JsonValue> {
    match item {
        Item::None => None,
        Item::Value(v) => Some(toml_value_to_json(v)),
        Item::Table(t) => {
            let mut map = serde_json::Map::new();
            for (k, v) in t.iter() {
                if let Some(jv) = toml_item_to_json(v) {
                    map.insert(k.to_string(), jv);
                }
            }
            Some(JsonValue::Object(map))
        }
        Item::ArrayOfTables(arr) => {
            let items = arr
                .iter()
                .map(|t| {
                    let mut map = serde_json::Map::new();
                    for (k, v) in t.iter() {
                        if let Some(jv) = toml_item_to_json(v) {
                            map.insert(k.to_string(), jv);
                        }
                    }
                    JsonValue::Object(map)
                })
                .collect();
            Some(JsonValue::Array(items))
        }
    }
}

fn toml_value_to_json(v: &TomlValue) -> JsonValue {
    match v {
        TomlValue::String(s) => JsonValue::String(s.value().clone()),
        TomlValue::Integer(i) => JsonValue::Number((*i.value()).into()),
        TomlValue::Float(f) => serde_json::Number::from_f64(*f.value())
            .map(JsonValue::Number)
            .unwrap_or(JsonValue::Null),
        TomlValue::Boolean(b) => JsonValue::Bool(*b.value()),
        TomlValue::Datetime(dt) => JsonValue::String(dt.value().to_string()),
        TomlValue::Array(arr) => JsonValue::Array(arr.iter().map(toml_value_to_json).collect()),
        TomlValue::InlineTable(tbl) => {
            let mut map = serde_json::Map::new();
            for (k, val) in tbl.iter() {
                map.insert(k.to_string(), toml_value_to_json(val));
            }
            JsonValue::Object(map)
        }
    }
}

fn apply_toml_ops(
    body: &str,
    ops: &[FastToolsStructuredOpInput],
) -> Result<(String, Vec<FastToolsStructuredChange>), FastToolsError> {
    let mut doc = body
        .parse::<DocumentMut>()
        .map_err(|err| FastToolsError::new("parse_error", format!("Failed to parse TOML: {err}")))?;
    let mut changes = Vec::with_capacity(ops.len());

    for op in ops {
        let tokens = parse_json_pointer(&op.pointer)?;
        if tokens.is_empty() {
            return Err(FastToolsError::new(
                "invalid_input",
                "TOML patch pointer cannot be empty.",
            ));
        }

        let mut table: &mut Table = doc.as_table_mut();
        for seg in &tokens[..tokens.len() - 1] {
            if !table.contains_key(seg) {
                if op.op == "remove" {
                    return Err(FastToolsError::new(
                        "pointer_not_found",
                        format!("TOML key \"{}\" was not found.", op.pointer),
                    ));
                }
                let mut new_tbl = Table::new();
                new_tbl.set_implicit(false);
                table.insert(seg, Item::Table(new_tbl));
            }
            table = table[seg].as_table_mut().ok_or_else(|| {
                FastToolsError::new(
                    "pointer_not_found",
                    format!("TOML parent \"{seg}\" is not a table in \"{}\".", op.pointer),
                )
            })?;
        }

        let leaf = &tokens[tokens.len() - 1];
        let previous = table.get(leaf).and_then(toml_item_to_json);

        if op.op == "remove" {
            if previous.is_none() {
                return Err(FastToolsError::new(
                    "pointer_not_found",
                    format!("TOML key \"{}\" was not found.", op.pointer),
                ));
            }
            table.remove(leaf);
            changes.push(FastToolsStructuredChange {
                pointer: op.pointer.clone(),
                op: "remove".to_string(),
                previous_value: previous,
                new_value: None,
            });
        } else if op.op == "set" {
            let new_val = op.value.clone().ok_or_else(|| {
                FastToolsError::new("invalid_input", "Missing value for set operation.")
            })?;
            let toml_val = json_to_toml_value(&new_val)?;
            if let Some(existing_item) = table.get_mut(leaf) {
                if let Some(existing_val) = existing_item.as_value_mut() {
                    let decor = existing_val.decor().clone();
                    let mut replacement = toml_val;
                    *replacement.decor_mut() = decor;
                    *existing_val = replacement;
                } else {
                    *existing_item = toml_edit::value(toml_val);
                }
            } else {
                table.insert(leaf, toml_edit::value(toml_val));
            }
            changes.push(FastToolsStructuredChange {
                pointer: op.pointer.clone(),
                op: "set".to_string(),
                previous_value: previous,
                new_value: Some(new_val),
            });
        } else {
            return Err(FastToolsError::new(
                "invalid_input",
                format!("Unsupported structured op \"{}\".", op.op),
            ));
        }
    }

    Ok((doc.to_string(), changes))
}

pub fn execute_patch_structured(
    request: &FastToolsPatchStructuredRequest,
) -> Result<FastToolsPatchStructuredResponse, FastToolsError> {
    if request.ops.is_empty() || request.ops.len() > FAST_TOOLS_MAX_STRUCTURED_OPS {
        return Err(FastToolsError::new(
            "invalid_input",
            format!("ops must contain 1..={FAST_TOOLS_MAX_STRUCTURED_OPS} entries."),
        ));
    }

    let _writing = lock_workspace_writes();
    let loaded = read_workspace_text_file(&request.cwd, &request.path)?;
    let current_etag = compute_file_etag(&loaded.bytes);
    let format = detect_format(&loaded.file.relative_path, request.format.as_deref())?;

    if let Some(expected_etag) = request.etag.as_deref() {
        if expected_etag != current_etag {
            return Ok(FastToolsPatchStructuredResponse::Stale {
                ok: false,
                stale: true,
                path: loaded.file.relative_path,
                current_etag: current_etag.clone(),
                reason: format!(
                    "File \"{}\" changed on disk (expected ETag {expected_etag}, current {current_etag}).",
                    request.path
                ),
            });
        }
    }

    let (has_bom, body_slice) = match loaded.text.strip_prefix('\u{FEFF}') {
        Some(rest) => (true, rest),
        None => (false, loaded.text.as_str()),
    };
    let crlf_pos = body_slice.find("\r\n");
    let lf_pos = body_slice.find('\n');
    let eol = match (crlf_pos, lf_pos) {
        (Some(c), Some(l)) if c < l => "\r\n",
        (Some(_), None) => "\r\n",
        _ => "\n",
    };

    let (next_body, changes) = if format == "toml" {
        apply_toml_ops(body_slice, &request.ops)?
    } else {
        let mut current = body_slice.to_string();
        let mut out_changes = Vec::with_capacity(request.ops.len());
        let allow_comments = format == "jsonc";
        for op in &request.ops {
            let (updated, change) = apply_single_jsonc_op(&current, allow_comments, op, eol)?;
            current = updated;
            out_changes.push(change);
        }
        (current, out_changes)
    };

    let next_text = if has_bom {
        format!("\u{FEFF}{next_body}")
    } else {
        next_body
    };
    let next_bytes = next_text.as_bytes();
    let new_etag = compute_file_etag(next_bytes);

    #[cfg(unix)]
    let mode = Some(loaded.file.mode);
    #[cfg(not(unix))]
    let mode = None;

    write_workspace_file_atomic(&loaded.file.absolute_path, next_bytes, mode)?;

    Ok(FastToolsPatchStructuredResponse::Applied {
        ok: true,
        path: loaded.file.relative_path,
        format: format.to_string(),
        previous_etag: current_etag,
        new_etag,
        changes,
    })
}
