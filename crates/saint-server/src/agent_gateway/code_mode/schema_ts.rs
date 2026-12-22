//! Prints a JSON Schema as a compact TypeScript type (TypeScript `jsonSchemaToTs.ts`), so a
//! signature costs a fraction of the raw schema's tokens. Properties come in the schema
//! map's order, which is alphabetical here.

use serde_json::{Map, Value};

const MAX_DEPTH: usize = 5;

fn is_identifier(key: &str) -> bool {
    let mut chars = key.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || matches!(c, '_' | '$'))
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '$'))
}

/// One line of at most `max` characters that cannot close a comment.
fn single_line(text: &str, max: usize) -> String {
    let line = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace("*/", "* /");
    if line.chars().count() <= max {
        return line;
    }
    super::output_guard::clip(&line, max - 1)
}

fn primitive(name: &str) -> &'static str {
    match name {
        "string" => "string",
        "number" | "integer" => "number",
        "boolean" => "boolean",
        "null" => "null",
        _ => "unknown",
    }
}

fn unique(types: impl Iterator<Item = String>) -> Vec<String> {
    let mut seen = Vec::new();
    for item in types {
        if !seen.contains(&item) {
            seen.push(item);
        }
    }
    seen
}

pub(super) fn required_keys(schema: &Value) -> Vec<&str> {
    schema["required"]
        .as_array()
        .map(|keys| keys.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

fn ts_type(schema: &Value, docs: bool, depth: usize) -> String {
    let Some(object) = schema.as_object().filter(|_| depth <= MAX_DEPTH) else {
        return "unknown".to_string();
    };
    if let Some(constant) = object.get("const") {
        return constant.to_string();
    }
    let list = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_array)
            .filter(|items| !items.is_empty())
    };
    if let Some(members) = list("enum") {
        let mut shown: Vec<String> = members.iter().take(24).map(Value::to_string).collect();
        if members.len() > 24 {
            shown.push("string".to_string());
        }
        return shown.join(" | ");
    }
    let nested = |items: &[Value]| unique(items.iter().map(|v| ts_type(v, docs, depth + 1)));
    if let Some(variants) = list("anyOf").or_else(|| list("oneOf")) {
        let rendered = nested(variants);
        return match rendered.as_slice() {
            [only] => only.clone(),
            many => format!("({})", many.join(" | ")),
        };
    }
    if let Some(parts) = list("allOf") {
        return nested(parts).join(" & ");
    }
    if let Some(types) = list("type") {
        let rendered = unique(types.iter().filter_map(Value::as_str).map(|name| {
            if matches!(name, "object" | "array") {
                let mut single = object.clone();
                single.insert("type".to_string(), name.into());
                ts_type(&Value::Object(single), docs, depth)
            } else {
                primitive(name).to_string()
            }
        }));
        return if rendered.is_empty() {
            "unknown".to_string()
        } else {
            rendered.join(" | ")
        };
    }
    let kind = object.get("type").and_then(Value::as_str);
    if kind == Some("array") || (kind.is_none() && object.contains_key("items")) {
        return match object.get("items") {
            Some(Value::Array(items)) => {
                let tuple: Vec<String> =
                    items.iter().map(|v| ts_type(v, docs, depth + 1)).collect();
                format!("[{}]", tuple.join(", "))
            }
            items => {
                let item = items.map_or_else(
                    || "unknown".to_string(),
                    |items| ts_type(items, docs, depth + 1),
                );
                if item
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '$'))
                {
                    format!("{item}[]")
                } else {
                    format!("Array<{item}>")
                }
            }
        };
    }
    let properties = object.get("properties").and_then(Value::as_object);
    if kind == Some("object") || properties.is_some() || object.contains_key("additionalProperties")
    {
        return match properties.filter(|p| !p.is_empty()) {
            Some(properties) => object_type(schema, properties, docs, depth),
            None => match object.get("additionalProperties") {
                Some(values @ Value::Object(_)) => {
                    format!("Record<string, {}>", ts_type(values, docs, depth + 1))
                }
                Some(Value::Bool(false)) => "Record<string, never>".to_string(),
                _ => "Record<string, unknown>".to_string(),
            },
        };
    }
    kind.map_or("unknown", primitive).to_string()
}

fn object_type(
    schema: &Value,
    properties: &Map<String, Value>,
    docs: bool,
    depth: usize,
) -> String {
    let required = required_keys(schema);
    let block = docs && depth <= 1;
    let fields: Vec<String> = properties
        .iter()
        .map(|(key, property)| {
            let name = if is_identifier(key) {
                key.clone()
            } else {
                Value::from(key.as_str()).to_string()
            };
            let optional = if required.contains(&key.as_str()) {
                ""
            } else {
                "?"
            };
            let line = format!("{name}{optional}: {}", ts_type(property, docs, depth + 1));
            if !block {
                return line;
            }
            match property["description"].as_str().map(str::trim) {
                Some(doc) if !doc.is_empty() => {
                    format!("  /** {} */\n  {line};", single_line(doc, 140))
                }
                _ => format!("  {line};"),
            }
        })
        .collect();
    if block {
        format!("{{\n{}\n}}", fields.join("\n"))
    } else {
        format!("{{ {} }}", fields.join("; "))
    }
}

/// One SDK method as a commented TypeScript declaration. `input` is optional when nothing in
/// it is required.
pub(super) fn method_declaration(entry: &super::sdk_catalog::SdkEntry, full: bool) -> String {
    let schema = &entry.input_schema;
    let mode = if entry.read_only {
        "read-only"
    } else if entry.destructive {
        "mutating"
    } else {
        "action"
    };
    let header = format!(
        "// [{mode}] {} (mcp: {})",
        single_line(&entry.description, if full { 320 } else { 150 }),
        entry.tool_name
    );
    let path = entry.sdk_path();
    let properties = schema["properties"].as_object();
    if properties.map_or(true, Map::is_empty) && schema["additionalProperties"] == false {
        return format!("{header}\n{path}(): Promise<unknown>;");
    }
    let needs_input = required_keys(schema)
        .iter()
        .any(|key| properties.is_some_and(|p| p.contains_key(*key)));
    let optional = if needs_input { "" } else { "?" };
    format!(
        "{header}\n{path}(input{optional}: {}): Promise<unknown>;",
        ts_type(schema, full, 0)
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn schemas_print_like_typescript() {
        let cases = [
            (json!({"type": "integer"}), "number"),
            (json!({"const": "a"}), "\"a\""),
            (json!({"enum": ["a", 1]}), "\"a\" | 1"),
            (json!({"type": ["string", "null"]}), "string | null"),
            (
                json!({"type": "array", "items": {"type": "string"}}),
                "string[]",
            ),
            (
                json!({"items": {"anyOf": [{"type": "string"}, {"type": "number"}]}}),
                "Array<(string | number)>",
            ),
            (
                json!({"items": [{"type": "string"}, {}]}),
                "[string, unknown]",
            ),
            (
                json!({"allOf": [{"type": "string"}, {"type": "string"}]}),
                "string",
            ),
            (
                json!({"type": "object", "additionalProperties": {"type": "number"}}),
                "Record<string, number>",
            ),
            (json!({"type": "object"}), "Record<string, unknown>"),
            (
                json!({"type": "object", "additionalProperties": false}),
                "Record<string, never>",
            ),
            (
                json!({"properties": {"a-b": {"type": "string"}, "c": {}}, "required": ["c"]}),
                "{ \"a-b\"?: string; c: unknown }",
            ),
            (json!(null), "unknown"),
        ];
        for (schema, expected) in cases {
            assert_eq!(ts_type(&schema, false, 0), expected, "{schema}");
        }
        let documented =
            json!({"properties": {"a": {"type": "string", "description": "One\n */ two"}}});
        assert_eq!(
            ts_type(&documented, true, 0),
            "{\n  /** One * / two */\n  a?: string;\n}"
        );
    }
}
