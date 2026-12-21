//! Argument readers shared by the gateway tools (TypeScript `agentGateway/toolInput.ts`), with
//! TypeScript's error texts.

use serde_json::Value;

use super::ToolFailure;

pub(super) fn read_string(
    args: &Value,
    name: &str,
    required: bool,
) -> Result<Option<String>, ToolFailure> {
    match &args[name] {
        Value::Null => {
            if required {
                Err(format!("Missing required argument \"{name}\".").into())
            } else {
                Ok(None)
            }
        }
        Value::String(text) if !text.trim().is_empty() => Ok(Some(text.trim().to_string())),
        _ => Err(format!("Argument \"{name}\" must be a non-empty string.").into()),
    }
}

pub(super) fn required_string(args: &Value, name: &str) -> Result<String, ToolFailure> {
    Ok(read_string(args, name, true)?.unwrap_or_default())
}

pub(super) fn read_number(args: &Value, name: &str) -> Result<Option<f64>, ToolFailure> {
    match &args[name] {
        Value::Null => Ok(None),
        Value::Number(n) => n
            .as_f64()
            .filter(|v| v.is_finite())
            .map(Some)
            .ok_or_else(|| format!("Argument \"{name}\" must be a number.").into()),
        _ => Err(format!("Argument \"{name}\" must be a number.").into()),
    }
}

pub(super) fn read_bool(args: &Value, name: &str) -> Result<Option<bool>, ToolFailure> {
    match &args[name] {
        Value::Null => Ok(None),
        Value::Bool(b) => Ok(Some(*b)),
        _ => Err(format!("Argument \"{name}\" must be a boolean.").into()),
    }
}

pub(super) fn read_record<'a>(
    args: &'a Value,
    name: &str,
) -> Result<Option<&'a Value>, ToolFailure> {
    match &args[name] {
        Value::Null => Ok(None),
        value @ Value::Object(_) => Ok(Some(value)),
        _ => Err(format!("Argument \"{name}\" must be an object.").into()),
    }
}
