//! Tool input schema cleanup for MCP clients (TypeScript `sanitizeToolInputSchema.ts`).
//!
//! Some clients reject recursive schemas, so acyclic local `#/$defs/<Name>` references are
//! inlined and references in a `$defs` cycle (or pointing nowhere) become a free-form object.
//! `required` lists are deduplicated. Arguments are still validated by each tool.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

const FALLBACK_OBJECT_DESCRIPTION: &str = "Free-form JSON object (depth 20, 256 KiB max).";
const DEFS_PREFIX: &str = "#/$defs/";

/// The `<Name>` of an exact local pointer `#/$defs/<Name>`.
fn def_name(reference: &str) -> Option<&str> {
    let rest = reference.strip_prefix(DEFS_PREFIX)?;
    (!rest.is_empty() && !rest.contains('/')).then_some(rest)
}

fn collect_ref_targets(node: &Value, into: &mut HashSet<String>) {
    match node {
        Value::Array(items) => items.iter().for_each(|i| collect_ref_targets(i, into)),
        Value::Object(map) => {
            if let Some(target) = map.get("$ref").and_then(Value::as_str).and_then(def_name) {
                into.insert(target.to_string());
            }
            map.values().for_each(|v| collect_ref_targets(v, into));
        }
        _ => {}
    }
}

/// `$defs` entries that can reach themselves through local references.
fn recursive_defs(defs: &Map<String, Value>) -> HashSet<String> {
    let edges: HashMap<&str, HashSet<String>> = defs
        .iter()
        .map(|(name, body)| {
            let mut targets = HashSet::new();
            collect_ref_targets(body, &mut targets);
            (name.as_str(), targets)
        })
        .collect();
    let mut recursive = HashSet::new();
    for name in edges.keys() {
        let mut stack: Vec<&str> = edges[name].iter().map(String::as_str).collect();
        let mut seen = HashSet::new();
        while let Some(next) = stack.pop() {
            if next == *name {
                recursive.insert(name.to_string());
                break;
            }
            if !seen.insert(next) {
                continue;
            }
            if let Some(follow) = edges.get(next) {
                stack.extend(follow.iter().map(String::as_str));
            }
        }
    }
    recursive
}

fn fallback_object(node: &Map<String, Value>) -> Value {
    let description = node
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or(FALLBACK_OBJECT_DESCRIPTION);
    json!({ "type": "object", "description": description })
}

fn sanitize_node(node: &Value, defs: &Map<String, Value>, recursive: &HashSet<String>) -> Value {
    match node {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|i| sanitize_node(i, defs, recursive))
                .collect(),
        ),
        Value::Object(map) => {
            if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
                let target = def_name(reference);
                let body = target.and_then(|t| defs.get(t)).and_then(Value::as_object);
                let Some(body) = body.filter(|_| !target.is_some_and(|t| recursive.contains(t)))
                else {
                    return fallback_object(map);
                };
                let mut merged = body.clone();
                for (key, value) in map {
                    if key != "$ref" {
                        merged.insert(key.clone(), sanitize_node(value, defs, recursive));
                    }
                }
                return sanitize_node(&Value::Object(merged), defs, recursive);
            }
            let mut out = Map::new();
            for (key, value) in map {
                if key == "$defs" {
                    continue;
                }
                if key == "required" {
                    if let Value::Array(entries) = value {
                        let mut seen = HashSet::new();
                        let unique: Vec<Value> = entries
                            .iter()
                            .filter_map(Value::as_str)
                            .filter(|entry| seen.insert(*entry))
                            .map(|entry| json!(entry))
                            .collect();
                        out.insert(key.clone(), Value::Array(unique));
                        continue;
                    }
                }
                out.insert(key.clone(), sanitize_node(value, defs, recursive));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// TypeScript `sanitizeToolInputSchema`.
pub(crate) fn sanitize_tool_input_schema(schema: &Value) -> Value {
    let empty = Map::new();
    let defs = schema
        .get("$defs")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    sanitize_node(schema, defs, &recursive_defs(defs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inlines_acyclic_refs_and_flattens_cycles() {
        let schema = json!({
            "type": "object",
            "required": ["a", "a", 3, "b"],
            "properties": {
                "a": { "$ref": "#/$defs/Leaf", "description": "kept" },
                "b": { "$ref": "#/$defs/Json" },
                "c": { "$ref": "#/elsewhere" },
            },
            "$defs": {
                "Leaf": { "type": "string", "description": "leaf" },
                "Json": { "anyOf": [{ "type": "array", "items": { "$ref": "#/$defs/Json" } }] },
            },
        });
        assert_eq!(
            sanitize_tool_input_schema(&schema),
            json!({
                "type": "object",
                "required": ["a", "b"],
                "properties": {
                    "a": { "type": "string", "description": "kept" },
                    "b": { "type": "object", "description": FALLBACK_OBJECT_DESCRIPTION },
                    "c": { "type": "object", "description": FALLBACK_OBJECT_DESCRIPTION },
                },
            })
        );
    }
}
