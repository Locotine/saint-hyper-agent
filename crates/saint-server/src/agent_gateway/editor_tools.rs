//! Editor gateway tools (TypeScript `agentGateway/editorTools.ts`): the workspace's TypeScript
//! language service and the Node.js debugger, owned by the calling thread.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{json, Value};

use super::tool_input::{read_bool, read_string};
use super::{load_tools, GatewayCaller, GatewayTool, ToolFailure, ToolGroup};
use crate::rpc::editor_debug::EditorDebugRuntime;
use crate::AppState;

type ToolResult = Result<Value, ToolFailure>;

const MAX_SOURCE_FILE_CHARS: usize = 2_000_000;
const MAX_POST_APPLY_DIAGNOSTIC_FILES: usize = 20;
const MAX_DEBUG_POLL_WAIT_MS: i64 = 5_000;
const DEBUG_POLL_STEP_MS: u64 = 100;
const MAX_BREAKPOINTS: usize = 1_000;

pub(super) fn tools() -> Vec<GatewayTool> {
    load_tools(include_str!("editor_tools.json"), ToolGroup::Editor)
}

pub(super) async fn call(
    state: &Arc<AppState>,
    caller: &GatewayCaller,
    name: &str,
    args: &Value,
) -> ToolResult {
    // Every other file tool calls it `path`, and models send that here too.
    let renamed = (args["relativePath"].is_null() && args["path"].is_string()).then(|| {
        let mut args = args.clone();
        args["relativePath"] = args["path"].take();
        args
    });
    let args = renamed.as_ref().unwrap_or(args);
    match name {
        "saint_lsp_diagnostics" => lsp_diagnostics(state, caller, args).await,
        "saint_lsp_definition" => lsp_definition(state, caller, args).await,
        "saint_lsp_references" => lsp_references(state, caller, args).await,
        "saint_lsp_symbols" => lsp_symbols(state, caller, args).await,
        "saint_lsp_refactor" => lsp_refactor(state, caller, args).await,
        "saint_debug_start" => debug_start(state, caller, args).await,
        "saint_debug_control" => debug_control(caller, args).await,
        "saint_debug_inspect" => debug_inspect(caller, args).await,
        "saint_debug_poll" => debug_poll(caller, args).await,
        other => Err(format!("Unknown Saint tool \"{other}\".").into()),
    }
}

// ---------------------------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------------------------

/// TypeScript `readIntArg`.
fn read_int(
    args: &Value,
    name: &str,
    required: bool,
    min: Option<i64>,
    max: Option<i64>,
) -> Result<Option<i64>, ToolFailure> {
    let value = match &args[name] {
        Value::Null => {
            return if required {
                Err(format!("Missing required argument \"{name}\".").into())
            } else {
                Ok(None)
            };
        }
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64)),
        _ => None,
    }
    .ok_or_else(|| ToolFailure::from(format!("Argument \"{name}\" must be an integer.")))?;
    if let Some(min) = min.filter(|min| value < *min) {
        return Err(format!("Argument \"{name}\" must be >= {min}.").into());
    }
    if let Some(max) = max.filter(|max| value > *max) {
        return Err(format!("Argument \"{name}\" must be <= {max}.").into());
    }
    Ok(Some(value))
}

/// TypeScript `readStringArrayArg`.
fn read_string_array(
    args: &Value,
    name: &str,
    max_items: usize,
) -> Result<Vec<String>, ToolFailure> {
    match &args[name] {
        Value::Null => Ok(Vec::new()),
        Value::Array(items) if items.len() <= max_items => items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| format!("Argument \"{name}[{index}]\" must be a string.").into())
            })
            .collect(),
        _ => Err(
            format!("Argument \"{name}\" must be an array of at most {max_items} strings.").into(),
        ),
    }
}

/// TypeScript `normalizeRelativeWorkspacePath`.
fn normalize_relative_path(raw: &str) -> Result<String, ToolFailure> {
    let replaced = raw.trim().replace('\\', "/");
    let trimmed = replaced.strip_prefix("./").unwrap_or(&replaced);
    let windows_absolute = {
        let bytes = trimmed.as_bytes();
        bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
    };
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || (cfg!(windows) && windows_absolute)
        || trimmed.contains('\0')
        || trimmed
            .split('/')
            .any(|part| part == ".." || part == ".git")
    {
        return Err(format!("Expected a workspace-relative file path, received \"{raw}\".").into());
    }
    Ok(trimmed.to_string())
}

/// TypeScript `resolveWorkspaceRoot` with the editor tools' message.
fn require_workspace_cwd(state: &AppState, caller: &GatewayCaller) -> Result<String, ToolFailure> {
    let root = super::require_thread_shell(state, &caller.thread_id)
        .ok()
        .and_then(|thread| {
            let project_id = thread["projectId"].as_str()?.to_string();
            let project = super::visible_project(state, &project_id).ok()??;
            super::thread_write_tools::thread_workspace_cwd(&thread, &project)
        });
    root.ok_or_else(|| "This thread has no resolved project workspace.".into())
}

/// The error text Node gives for a failed `realpath`.
fn realpath_error(path: &Path, error: &std::io::Error) -> ToolFailure {
    if error.kind() == std::io::ErrorKind::NotFound {
        format!(
            "ENOENT: no such file or directory, realpath '{}'",
            path.display()
        )
        .into()
    } else {
        error.to_string().into()
    }
}

/// TypeScript `readWorkspaceFileContents`: the file must resolve inside the workspace.
async fn read_workspace_file(root: &str, relative_path: &str) -> Result<String, ToolFailure> {
    let canonical_root = tokio::fs::canonicalize(root)
        .await
        .map_err(|e| realpath_error(Path::new(root), &e))?;
    let candidate = canonical_root.join(relative_path);
    let real = tokio::fs::canonicalize(&candidate)
        .await
        .map_err(|e| realpath_error(&candidate, &e))?;
    if !saint_fast_tools::paths::is_contained_path(&canonical_root, &real) {
        return Err(format!("Path \"{relative_path}\" escapes the thread workspace.").into());
    }
    let bytes = tokio::fs::read(&real).await.map_err(|e| e.to_string())?;
    let contents = String::from_utf8_lossy(&bytes).into_owned();
    if contents.encode_utf16().count() > MAX_SOURCE_FILE_CHARS {
        return Err(format!(
            "File \"{relative_path}\" exceeds the {MAX_SOURCE_FILE_CHARS}-character language service limit."
        )
        .into());
    }
    Ok(contents)
}

/// TypeScript `lineCharacterToUtf16Offset`: 1-based position to a UTF-16 offset.
fn line_character_to_offset(contents: &str, line: i64, character: i64) -> usize {
    let units: Vec<u16> = contents.encode_utf16().collect();
    let target_line = line.max(1);
    let target_column = character.max(1) as usize;
    let mut index = 0usize;
    let mut current = 1i64;
    while current < target_line && index < units.len() {
        match units[index..].iter().position(|u| *u == 10) {
            Some(newline) => {
                index += newline + 1;
                current += 1;
            }
            None => return units.len(),
        }
    }
    let end = match units[index..].iter().position(|u| *u == 10) {
        None => units.len(),
        Some(rel) => {
            let at = index + rel;
            if at > index && units[at - 1] == 13 {
                at - 1
            } else {
                at
            }
        }
    };
    end.min(index + (target_column - 1))
}

/// TypeScript `utf16OffsetToLineCharacter`: a UTF-16 offset to a 1-based position.
fn offset_to_line_character(units: &[u16], offset: i64) -> (usize, usize) {
    let clamped = offset.clamp(0, units.len() as i64) as usize;
    let mut line = 1;
    let mut line_start = 0;
    for (i, unit) in units[..clamped].iter().enumerate() {
        if *unit == 10 {
            line += 1;
            line_start = i + 1;
        }
    }
    (line, clamped - line_start + 1)
}

fn int(value: &Value) -> i64 {
    value.as_i64().unwrap_or(0)
}

/// TypeScript `formatLocationForAgent`: 1-based positions.
fn format_location(location: &Value) -> Value {
    json!({
        "relativePath": location["relativePath"],
        "line": int(&location["line"]) + 1,
        "character": int(&location["character"]) + 1,
        "endLine": int(&location["endLine"]) + 1,
        "endCharacter": int(&location["endCharacter"]) + 1,
        "startOffset": location["start"],
        "length": location["length"],
    })
}

/// TypeScript `formatDiagnosticForAgent`.
fn format_diagnostic(diagnostic: &Value, units: &[u16]) -> Value {
    let start = int(&diagnostic["start"]);
    let (line, character) = offset_to_line_character(units, start);
    let (end_line, end_character) =
        offset_to_line_character(units, start + int(&diagnostic["length"]));
    json!({
        "severity": diagnostic["severity"],
        "code": diagnostic["code"],
        "message": diagnostic["message"],
        "line": line,
        "character": character,
        "endLine": end_line,
        "endCharacter": end_character,
        "unnecessary": diagnostic["unnecessary"],
        "deprecated": diagnostic["deprecated"],
    })
}

/// TypeScript `formatFileEditsForAgent`.
fn format_file_edits(file_edits: &Value) -> Value {
    let entries: Vec<Value> = file_edits
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| {
            let units: Vec<u16> = entry["expectedContents"]
                .as_str()
                .unwrap_or_default()
                .encode_utf16()
                .collect();
            let edits: Vec<Value> = entry["edits"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|edit| {
                    let start = int(&edit["start"]);
                    let (line, character) = offset_to_line_character(&units, start);
                    let (end_line, end_character) =
                        offset_to_line_character(&units, start + int(&edit["length"]));
                    json!({
                        "line": line,
                        "character": character,
                        "endLine": end_line,
                        "endCharacter": end_character,
                        "startOffset": edit["start"],
                        "length": edit["length"],
                        "newText": edit["newText"],
                    })
                })
                .collect();
            json!({ "relativePath": entry["relativePath"], "edits": edits })
        })
        .collect();
    json!(entries)
}

/// One language service request on the caller's current file snapshot.
async fn lsp_request(
    state: &AppState,
    cwd: &str,
    relative_path: &str,
    contents: &str,
    operation: &str,
    (offset, length): (usize, usize),
    extra: Option<(&str, &str)>,
) -> Result<Value, ToolFailure> {
    let mut payload = json!({
        "cwd": cwd,
        "relativePath": relative_path,
        "documents": [{ "relativePath": relative_path, "contents": contents, "version": 1 }],
        "operation": operation,
        "offset": offset,
        "length": length,
    });
    if let Some((key, value)) = extra {
        payload[key] = json!(value);
    }
    state
        .editor
        .request(payload)
        .await
        .map_err(|e| ToolFailure::Text(e.message))
}

/// TypeScript `LSP_SOURCE_FILE_PATTERN`.
fn is_lsp_source(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [".js", ".cjs", ".mjs", ".ts", ".cts", ".mts", ".jsx", ".tsx"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

/// TypeScript `collectErrorDiagnostics`: errors left in files Saint just wrote.
async fn collect_error_diagnostics(state: &AppState, cwd: &str, paths: &[String]) -> Vec<Value> {
    let mut errors = Vec::new();
    for relative_path in paths
        .iter()
        .filter(|p| is_lsp_source(p))
        .take(MAX_POST_APPLY_DIAGNOSTIC_FILES)
    {
        let Ok(contents) = read_workspace_file(cwd, relative_path).await else {
            continue;
        };
        let Ok(result) = lsp_request(
            state,
            cwd,
            relative_path,
            &contents,
            "diagnostics",
            (0, 0),
            None,
        )
        .await
        else {
            continue;
        };
        let units: Vec<u16> = contents.encode_utf16().collect();
        for diagnostic in result["diagnostics"].as_array().into_iter().flatten() {
            if diagnostic["severity"] != "error" {
                continue;
            }
            let formatted = format_diagnostic(diagnostic, &units);
            errors.push(json!({
                "relativePath": relative_path,
                "line": formatted["line"],
                "character": formatted["character"],
                "code": formatted["code"],
                "message": formatted["message"],
            }));
        }
    }
    errors
}

/// The file path and 1-based position arguments of the position tools.
fn read_position(args: &Value) -> Result<(String, i64, i64), ToolFailure> {
    let relative_path =
        normalize_relative_path(&read_string(args, "relativePath", true)?.unwrap_or_default())?;
    let line = read_int(args, "line", true, Some(1), None)?.unwrap_or(1);
    let character = read_int(args, "character", true, Some(1), None)?.unwrap_or(1);
    Ok((relative_path, line, character))
}

// ---------------------------------------------------------------------------------------------
// Language service tools
// ---------------------------------------------------------------------------------------------

async fn lsp_diagnostics(
    state: &Arc<AppState>,
    caller: &GatewayCaller,
    args: &Value,
) -> ToolResult {
    let relative_path =
        normalize_relative_path(&read_string(args, "relativePath", true)?.unwrap_or_default())?;
    let cwd = require_workspace_cwd(state, caller)?;
    let contents = read_workspace_file(&cwd, &relative_path).await?;
    let result = lsp_request(
        state,
        &cwd,
        &relative_path,
        &contents,
        "diagnostics",
        (0, 0),
        None,
    )
    .await?;
    let units: Vec<u16> = contents.encode_utf16().collect();
    let diagnostics: Vec<Value> = result["diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|d| format_diagnostic(d, &units))
        .collect();
    Ok(json!({
        "relativePath": relative_path,
        "count": diagnostics.len(),
        "diagnostics": diagnostics,
    }))
}

fn locations(result: &Value) -> Vec<Value> {
    result["locations"]
        .as_array()
        .into_iter()
        .flatten()
        .map(format_location)
        .collect()
}

async fn lsp_definition(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let (relative_path, line, character) = read_position(args)?;
    let kind = read_string(args, "kind", false)?;
    if kind
        .as_deref()
        .is_some_and(|k| !matches!(k, "definition" | "typeDefinition" | "hover" | "signature"))
    {
        return Err(
            "Argument \"kind\" must be one of \"definition\", \"typeDefinition\", \"hover\", \"signature\"."
                .into(),
        );
    }
    let cwd = require_workspace_cwd(state, caller)?;
    let contents = read_workspace_file(&cwd, &relative_path).await?;
    let offset = line_character_to_offset(&contents, line, character);
    let run = |operation: &'static str| {
        lsp_request(
            state,
            &cwd,
            &relative_path,
            &contents,
            operation,
            (offset, 0),
            None,
        )
    };
    let mut out = json!({
        "relativePath": relative_path,
        "line": line,
        "character": character,
    });
    match kind.as_deref() {
        Some("signature") => {
            let res = run("signature").await?;
            out["signatures"] = res
                .get("signatures")
                .cloned()
                .filter(|v| !v.is_null())
                .unwrap_or_else(|| json!([]));
            for key in ["activeSignature", "activeParameter"] {
                if let Some(value) = res.get(key).filter(|v| !v.is_null()) {
                    out[key] = value.clone();
                }
            }
        }
        Some("hover") => {
            let res = run("hover").await?;
            out["hover"] = res.get("text").cloned().unwrap_or(Value::Null);
        }
        Some(kind) => {
            let res = run(if kind == "definition" {
                "definition"
            } else {
                "typeDefinition"
            })
            .await?;
            out["kind"] = json!(kind);
            out["locations"] = json!(locations(&res));
        }
        None => {
            let (definition, hover) = tokio::join!(run("definition"), run("hover"));
            let (definition, hover) = (definition?, hover?);
            out["locations"] = json!(locations(&definition));
            out["hover"] = hover.get("text").cloned().unwrap_or(Value::Null);
        }
    }
    Ok(out)
}

async fn lsp_references(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let (relative_path, line, character) = read_position(args)?;
    let cwd = require_workspace_cwd(state, caller)?;
    let contents = read_workspace_file(&cwd, &relative_path).await?;
    let offset = line_character_to_offset(&contents, line, character);
    let result = lsp_request(
        state,
        &cwd,
        &relative_path,
        &contents,
        "references",
        (offset, 0),
        None,
    )
    .await?;
    let found = locations(&result);
    Ok(json!({
        "relativePath": relative_path,
        "line": line,
        "character": character,
        "count": found.len(),
        "locations": found,
    }))
}

async fn lsp_symbols(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let relative_path =
        normalize_relative_path(&read_string(args, "relativePath", true)?.unwrap_or_default())?;
    let query = read_string(args, "query", false)?;
    let cwd = require_workspace_cwd(state, caller)?;
    let contents = read_workspace_file(&cwd, &relative_path).await?;
    let operation = if query.is_some() {
        "workspaceSymbols"
    } else {
        "documentSymbols"
    };
    let result = lsp_request(
        state,
        &cwd,
        &relative_path,
        &contents,
        operation,
        (0, 0),
        query.as_deref().map(|q| ("query", q)),
    )
    .await?;
    let symbols: Vec<Value> = result["symbols"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|symbol| {
            let mut out = json!({
                "name": symbol["name"],
                "kind": symbol["kind"],
                "containerName": symbol["containerName"],
                "location": format_location(&symbol["location"]),
            });
            if symbol["extent"].is_object() {
                out["extent"] = format_location(&symbol["extent"]);
            }
            out
        })
        .collect();
    let mut out = json!({ "operation": operation, "relativePath": relative_path });
    if let Some(query) = query {
        out["query"] = json!(query);
    }
    out["count"] = json!(symbols.len());
    out["symbols"] = json!(symbols);
    Ok(out)
}

async fn lsp_refactor(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let relative_path =
        normalize_relative_path(&read_string(args, "relativePath", true)?.unwrap_or_default())?;
    let operation = read_string(args, "operation", true)?.unwrap_or_default();
    if !matches!(
        operation.as_str(),
        "rename" | "codeActions" | "organizeImports"
    ) {
        return Err(
            "Argument \"operation\" must be \"rename\", \"codeActions\", or \"organizeImports\"."
                .into(),
        );
    }
    let positioned = operation != "organizeImports";
    let line = read_int(args, "line", positioned, Some(1), None)?;
    let character = read_int(args, "character", positioned, Some(1), None)?;
    let end_line = read_int(args, "endLine", false, Some(1), None)?;
    let end_character = read_int(args, "endCharacter", false, Some(1), None)?;
    let new_name = read_string(args, "newName", operation == "rename")?;
    let apply = read_bool(args, "apply")? == Some(true);
    let action_index = read_int(
        args,
        "actionIndex",
        apply && operation == "codeActions",
        Some(0),
        None,
    )?;
    if apply && !super::caller_capabilities(state, caller).contains(&"workspace:write") {
        return Err("apply:true needs a full-access thread. Nothing was written; call again without apply and use your own file edit tool.".into());
    }
    let cwd = require_workspace_cwd(state, caller)?;
    let contents = read_workspace_file(&cwd, &relative_path).await?;
    let offset = match (line, character) {
        (Some(line), Some(character)) => line_character_to_offset(&contents, line, character),
        _ => 0,
    };
    let end_offset = match (end_line, end_character) {
        (Some(line), Some(character)) => line_character_to_offset(&contents, line, character),
        _ => offset,
    };
    let result = lsp_request(
        state,
        &cwd,
        &relative_path,
        &contents,
        &operation,
        (offset, end_offset.saturating_sub(offset)),
        new_name.as_deref().map(|n| ("newName", n)),
    )
    .await?;
    let actions = result["actions"].as_array().cloned().unwrap_or_default();
    if apply {
        let file_edits = if operation == "codeActions" {
            let index = action_index.unwrap_or(-1);
            let action = usize::try_from(index).ok().and_then(|i| actions.get(i));
            let Some(action) = action else {
                return Err(format!(
                    "No code action at index {index}; {} available. Nothing was written.",
                    actions.len()
                )
                .into());
            };
            action["edits"].clone()
        } else {
            result["edits"].clone()
        };
        let edits = workspace_file_edits(&file_edits);
        let root = cwd.clone();
        let files = tokio::task::spawn_blocking(move || apply_workspace_file_edits(&root, &edits))
            .await
            .map_err(|e| ToolFailure::Text(e.to_string()))?
            .map_err(ToolFailure::Text)?;
        let changed: Vec<String> = files.iter().map(|(path, _)| path.clone()).collect();
        let errors = collect_error_diagnostics(state, &cwd, &changed).await;
        let files: Vec<Value> = files
            .into_iter()
            .map(|(path, edits)| json!({ "relativePath": path, "edits": edits }))
            .collect();
        return Ok(json!({
            "operation": operation,
            "applied": true,
            "files": files,
            "errors": errors,
        }));
    }
    if operation == "codeActions" {
        let listed: Vec<Value> = actions
            .iter()
            .map(|action| {
                json!({
                    "title": action["title"],
                    "kind": action["kind"],
                    "edits": format_file_edits(&action["edits"]),
                })
            })
            .collect();
        return Ok(json!({
            "operation": operation,
            "relativePath": relative_path,
            "actions": listed,
        }));
    }
    Ok(json!({
        "operation": operation,
        "relativePath": relative_path,
        "edits": format_file_edits(&result["edits"]),
    }))
}

// ---------------------------------------------------------------------------------------------
// Workspace file edits (TypeScript `workspaceFileEdits.ts`)
// ---------------------------------------------------------------------------------------------

struct TextEdit {
    start: i64,
    length: i64,
    new_text: String,
}

struct FileEdit {
    relative_path: String,
    expected_contents: String,
    edits: Vec<TextEdit>,
}

fn workspace_file_edits(value: &Value) -> Vec<FileEdit> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| FileEdit {
            relative_path: entry["relativePath"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            expected_contents: entry["expectedContents"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            edits: entry["edits"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|edit| TextEdit {
                    start: int(&edit["start"]),
                    length: int(&edit["length"]),
                    new_text: edit["newText"].as_str().unwrap_or_default().to_string(),
                })
                .collect(),
        })
        .collect()
}

/// TypeScript `applyTextEdits`: back to front over UTF-16 offsets, refusing overlaps.
fn apply_text_edits(contents: &str, edits: &[TextEdit]) -> Result<String, String> {
    let mut ordered: Vec<&TextEdit> = edits.iter().collect();
    ordered.sort_by_key(|edit| std::cmp::Reverse(edit.start));
    let mut units: Vec<u16> = contents.encode_utf16().collect();
    let mut floor = units.len() as i64;
    for edit in ordered {
        let end = edit.start + edit.length;
        if edit.start < 0 || edit.length < 0 || end > floor {
            return Err(
                "Edits overlap or fall outside the file they were computed against.".to_string(),
            );
        }
        let replacement: Vec<u16> = edit.new_text.encode_utf16().collect();
        units.splice(edit.start as usize..end as usize, replacement);
        floor = edit.start;
    }
    Ok(String::from_utf16_lossy(&units))
}

struct PreparedFile {
    relative_path: String,
    absolute_path: PathBuf,
    original: String,
    next: String,
    edits: usize,
}

/// Writes through a temporary file in the same directory, keeping the file's permissions.
fn replace_file(path: &Path, contents: &str) -> std::io::Result<()> {
    let temporary = PathBuf::from(format!(
        "{}.saint-{}.tmp",
        path.display(),
        uuid::Uuid::new_v4()
    ));
    let permissions = std::fs::metadata(path).map(|m| m.permissions());
    let result = std::fs::write(&temporary, contents)
        .and_then(|()| match permissions {
            Ok(permissions) => std::fs::set_permissions(&temporary, permissions),
            Err(_) => Ok(()),
        })
        .and_then(|()| std::fs::rename(&temporary, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// TypeScript `applyWorkspaceFileEdits`: checks every file first, then writes; a failure part
/// way restores the files already written. Returns each changed file and its edit count.
fn apply_workspace_file_edits(
    root: &str,
    file_edits: &[FileEdit],
) -> Result<Vec<(String, usize)>, String> {
    let canonical_root = std::fs::canonicalize(root).map_err(|e| e.to_string())?;
    let _writing = saint_fast_tools::paths::lock_workspace_writes();
    let mut prepared = Vec::new();
    for file_edit in file_edits {
        let absolute_path = std::fs::canonicalize(canonical_root.join(&file_edit.relative_path))
            .map_err(|_| format!("File \"{}\" no longer exists.", file_edit.relative_path))?;
        if !saint_fast_tools::paths::is_contained_path(&canonical_root, &absolute_path) {
            return Err(format!(
                "Path \"{}\" escapes the thread workspace.",
                file_edit.relative_path
            ));
        }
        let bytes = std::fs::read(&absolute_path).map_err(|e| e.to_string())?;
        let original = String::from_utf8_lossy(&bytes).into_owned();
        if original != file_edit.expected_contents {
            return Err(format!(
                "File \"{}\" changed after the edits were computed; nothing was written. Recompute and retry.",
                file_edit.relative_path
            ));
        }
        let next = apply_text_edits(&original, &file_edit.edits)?;
        prepared.push(PreparedFile {
            relative_path: file_edit.relative_path.clone(),
            absolute_path,
            original,
            next,
            // TypeScript reports the edit count of the first entry for the path.
            edits: file_edits
                .iter()
                .find(|entry| entry.relative_path == file_edit.relative_path)
                .map_or(0, |entry| entry.edits.len()),
        });
    }
    let changed: Vec<&PreparedFile> = prepared.iter().filter(|f| f.next != f.original).collect();
    let mut written: Vec<&PreparedFile> = Vec::new();
    for file in &changed {
        if let Err(cause) = replace_file(&file.absolute_path, &file.next) {
            for done in written.iter().rev() {
                let _ = replace_file(&done.absolute_path, &done.original);
            }
            return Err(format!(
                "Writing the edits failed and was rolled back: {cause}"
            ));
        }
        written.push(file);
    }
    Ok(changed
        .iter()
        .map(|f| (f.relative_path.clone(), f.edits))
        .collect())
}

// ---------------------------------------------------------------------------------------------
// Debugger tools
// ---------------------------------------------------------------------------------------------

/// The debugger sessions of one calling thread (TypeScript owner `agent-debug:<threadId>`):
/// another thread or a browser connection cannot see or drive them.
fn debug_runtime(caller: &GatewayCaller) -> EditorDebugRuntime {
    static RUNTIMES: OnceLock<Mutex<HashMap<String, EditorDebugRuntime>>> = OnceLock::new();
    RUNTIMES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(caller.thread_id.clone())
        .or_default()
        .clone()
}

fn debug_failure(error: crate::rpc_ws::RpcError) -> ToolFailure {
    ToolFailure::Text(error.message)
}

/// TypeScript `parseBreakpointsArg`.
fn read_breakpoints(args: &Value, default_path: Option<&str>) -> Result<Vec<Value>, ToolFailure> {
    let items = match &args["breakpoints"] {
        Value::Null => return Ok(Vec::new()),
        Value::Array(items) if items.len() <= MAX_BREAKPOINTS => items,
        _ => return Err("Argument \"breakpoints\" must be an array of at most 1000 items.".into()),
    };
    items
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            if !entry.is_object() {
                return Err(format!("Argument \"breakpoints[{index}]\" must be an object.").into());
            }
            let raw_path = entry["relativePath"].as_str().or(default_path);
            let Some(raw_path) = raw_path.filter(|p| !p.is_empty()) else {
                return Err(
                    format!("Argument \"breakpoints[{index}].relativePath\" is required.").into(),
                );
            };
            let relative_path = normalize_relative_path(raw_path)?;
            let line = entry["line"]
                .as_i64()
                .filter(|line| *line >= 1)
                .ok_or_else(|| {
                    ToolFailure::from(format!(
                        "Argument \"breakpoints[{index}].line\" must be an integer >= 1."
                    ))
                })?;
            let mut out = json!({ "relativePath": relative_path, "line": line });
            for key in ["condition", "hitCondition", "logMessage"] {
                if let Some(text) = entry[key].as_str().filter(|t| !t.is_empty()) {
                    out[key] = json!(text);
                }
            }
            Ok(out)
        })
        .collect()
}

async fn debug_start(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let request = read_string(args, "request", false)?.unwrap_or_else(|| "launch".to_string());
    if request != "launch" && request != "attach" {
        return Err("Argument \"request\" must be \"launch\" or \"attach\".".into());
    }
    let launch = request == "launch";
    let raw_program = read_string(args, "program", launch)?;
    let program = if launch {
        normalize_relative_path(&raw_program.unwrap_or_default())?
    } else {
        raw_program.unwrap_or_else(|| "attach".to_string())
    };
    let port = read_int(
        args,
        "port",
        !launch,
        Some(if launch { 0 } else { 1 }),
        Some(65_535),
    )?;
    let stop_on_entry = read_bool(args, "stopOnEntry")?.unwrap_or(false);
    let cli_args = read_string_array(args, "args", 64)?;
    let breakpoints = read_breakpoints(args, None)?;
    let cwd = require_workspace_cwd(state, caller)?;
    debug_runtime(caller)
        .start(json!({
            "cwd": cwd,
            "request": request,
            "program": program,
            "args": cli_args,
            "port": port.unwrap_or(0),
            "stopOnEntry": stop_on_entry,
            "breakpoints": breakpoints,
        }))
        .await
        .map_err(debug_failure)
}

async fn debug_control(caller: &GatewayCaller, args: &Value) -> ToolResult {
    let session_id = read_string(args, "sessionId", true)?.unwrap_or_default();
    let action = read_string(args, "action", true)?.unwrap_or_default();
    if !matches!(
        action.as_str(),
        "continue" | "pause" | "next" | "stepIn" | "stepOut" | "setBreakpoints" | "disconnect"
    ) {
        return Err(format!("Unsupported debug control action \"{action}\".").into());
    }
    let connection_id = read_string(args, "connectionId", false)?;
    let thread_id = read_int(args, "threadId", false, Some(0), None)?;
    let relative_path = read_string(args, "relativePath", action == "setBreakpoints")?
        .map(|p| normalize_relative_path(&p))
        .transpose()?;
    let mut payload = json!({ "sessionId": session_id, "action": action });
    if let Some(connection_id) = connection_id {
        payload["connectionId"] = json!(connection_id);
    }
    if let Some(thread_id) = thread_id {
        payload["threadId"] = json!(thread_id);
    }
    if action == "setBreakpoints" {
        payload["breakpoints"] = json!(read_breakpoints(args, relative_path.as_deref())?);
    }
    if let Some(relative_path) = relative_path {
        payload["relativePath"] = json!(relative_path);
    }
    debug_runtime(caller)
        .action(payload)
        .await
        .map_err(debug_failure)
}

async fn debug_inspect(caller: &GatewayCaller, args: &Value) -> ToolResult {
    let session_id = read_string(args, "sessionId", true)?.unwrap_or_default();
    let action = read_string(args, "action", true)?.unwrap_or_default();
    if !matches!(
        action.as_str(),
        "threads" | "stackTrace" | "scopes" | "variables" | "evaluate"
    ) {
        return Err(format!("Unsupported debug inspect action \"{action}\".").into());
    }
    let mut payload = json!({ "sessionId": session_id, "action": action });
    if let Some(connection_id) = read_string(args, "connectionId", false)? {
        payload["connectionId"] = json!(connection_id);
    }
    for key in ["threadId", "frameId", "variablesReference"] {
        if let Some(value) = read_int(args, key, false, Some(0), None)? {
            payload[key] = json!(value);
        }
    }
    if let Some(expression) = read_string(args, "expression", action == "evaluate")? {
        payload["expression"] = json!(expression);
    }
    if let Some(context) = read_string(args, "context", false)? {
        if !matches!(context.as_str(), "watch" | "repl" | "hover") {
            return Err("Argument \"context\" must be \"watch\", \"repl\", or \"hover\".".into());
        }
        payload["context"] = json!(context);
    }
    debug_runtime(caller)
        .action(payload)
        .await
        .map_err(debug_failure)
}

async fn debug_poll(caller: &GatewayCaller, args: &Value) -> ToolResult {
    let session_id = read_string(args, "sessionId", true)?.unwrap_or_default();
    let after = read_int(args, "after", false, Some(0), None)?.unwrap_or(0);
    let wait_ms =
        read_int(args, "waitMs", false, Some(0), Some(MAX_DEBUG_POLL_WAIT_MS))?.unwrap_or(0);
    let runtime = debug_runtime(caller);
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(wait_ms as u64);
    loop {
        let snapshot = runtime
            .poll(json!({ "sessionId": session_id, "after": after }))
            .await
            .map_err(debug_failure)?;
        let has_events = snapshot["events"].as_array().is_some_and(|e| !e.is_empty());
        if has_events || snapshot["terminated"] == true || std::time::Instant::now() >= deadline {
            return Ok(snapshot);
        }
        tokio::time::sleep(std::time::Duration::from_millis(DEBUG_POLL_STEP_MS)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_gateway::fast_file_tools::tests::{call_with, setup};
    use crate::agent_gateway::flow_tools::tests::{body_of, text_of};

    #[test]
    fn positions_convert_like_typescript() {
        let text = "ab\r\ncd😀e\nlast";
        assert_eq!(
            line_character_to_offset(text, 1, 99),
            2,
            "stops before CRLF"
        );
        assert_eq!(line_character_to_offset(text, 2, 4), 7);
        assert_eq!(
            line_character_to_offset(text, 9, 1),
            text.encode_utf16().count()
        );
        let units: Vec<u16> = text.encode_utf16().collect();
        assert_eq!(offset_to_line_character(&units, 7), (2, 4));
        assert_eq!(offset_to_line_character(&units, -3), (1, 1));
        assert!(normalize_relative_path("../x").is_err());
        assert_eq!(
            normalize_relative_path(" ./src\\a.ts ").unwrap(),
            "src/a.ts"
        );
    }

    #[test]
    fn file_edits_apply_all_or_nothing() {
        let dir = std::env::temp_dir().join(format!("saint-edits-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.ts"), "const 😀 = a;\n").unwrap();
        std::fs::write(dir.join("b.ts"), "a();\n").unwrap();
        let root = dir.to_string_lossy().to_string();
        let edit = |path: &str, expected: &str, start: i64, length: i64, text: &str| FileEdit {
            relative_path: path.into(),
            expected_contents: expected.into(),
            edits: vec![TextEdit {
                start,
                length,
                new_text: text.into(),
            }],
        };
        let stale = apply_workspace_file_edits(
            &root,
            &[
                edit("a.ts", "const 😀 = a;\n", 11, 1, "b"),
                edit("b.ts", "changed", 0, 1, "b"),
            ],
        )
        .unwrap_err();
        assert_eq!(stale, "File \"b.ts\" changed after the edits were computed; nothing was written. Recompute and retry.");
        assert_eq!(
            std::fs::read_to_string(dir.join("a.ts")).unwrap(),
            "const 😀 = a;\n"
        );
        let overlap = apply_text_edits(
            "abcdef",
            &[
                TextEdit {
                    start: 1,
                    length: 3,
                    new_text: String::new(),
                },
                TextEdit {
                    start: 2,
                    length: 1,
                    new_text: String::new(),
                },
            ],
        )
        .unwrap_err();
        assert_eq!(
            overlap,
            "Edits overlap or fall outside the file they were computed against."
        );
        let files = apply_workspace_file_edits(
            &root,
            &[
                edit("a.ts", "const 😀 = a;\n", 11, 1, "b"),
                edit("b.ts", "a();\n", 0, 1, "b"),
            ],
        )
        .unwrap();
        assert_eq!(
            files,
            vec![("a.ts".to_string(), 1), ("b.ts".to_string(), 1)]
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("a.ts")).unwrap(),
            "const 😀 = b;\n"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn language_tools_read_and_refactor_typescript() {
        let (state, tmp, root) = setup();
        std::fs::write(
            root.join("src/lib.ts"),
            "export function greet(name: string) {\n  return name;\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/main.ts"),
            "import { greet } from \"./lib\";\nconst n: number = greet(\"x\");\n",
        )
        .unwrap();

        let diagnostics = body_of(
            &call_with(
                &state,
                "t-ro",
                false,
                "saint_lsp_diagnostics",
                json!({ "relativePath": "src/main.ts" }),
            )
            .await,
        );
        assert_eq!(diagnostics["count"], 2, "{diagnostics}");
        assert_eq!(diagnostics["diagnostics"][1]["unnecessary"], true);
        assert_eq!(diagnostics["diagnostics"][0]["code"], 2322);
        assert_eq!(diagnostics["diagnostics"][0]["line"], 2);
        assert_eq!(diagnostics["diagnostics"][0]["character"], 7);

        let definition = body_of(
            &call_with(
                &state,
                "t-ro",
                false,
                "saint_lsp_definition",
                json!({ "relativePath": "src/main.ts", "line": 2, "character": 20 }),
            )
            .await,
        );
        assert_eq!(
            definition["locations"][0]["relativePath"], "src/lib.ts",
            "{definition}"
        );
        assert_eq!(definition["locations"][0]["line"], 1);
        assert!(
            definition["hover"]
                .as_str()
                .unwrap_or_default()
                .contains("greet"),
            "{definition}"
        );

        let escape = call_with(
            &state,
            "t-ro",
            false,
            "saint_lsp_symbols",
            json!({ "path": "../x.ts" }),
        )
        .await;
        assert_eq!(
            text_of(&escape),
            "Expected a workspace-relative file path, received \"../x.ts\"."
        );

        let rename_args = json!({
            "relativePath": "src/lib.ts",
            "operation": "rename",
            "line": 1,
            "character": 17,
            "newName": "welcome",
            "apply": true,
        });
        let refused = call_with(
            &state,
            "t-ro",
            false,
            "saint_lsp_refactor",
            rename_args.clone(),
        )
        .await;
        assert!(
            text_of(&refused).starts_with("apply:true needs a full-access thread."),
            "{refused}"
        );
        let applied =
            body_of(&call_with(&state, "t-1", true, "saint_lsp_refactor", rename_args).await);
        assert_eq!(applied["applied"], true, "{applied}");
        assert_eq!(applied["files"].as_array().unwrap().len(), 2, "{applied}");
        assert_eq!(applied["errors"][0]["code"], 2322, "{applied}");
        assert!(std::fs::read_to_string(root.join("src/main.ts"))
            .unwrap()
            .contains("welcome(\"x\")"));
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn debugger_sessions_belong_to_the_calling_thread() {
        let (state, tmp, root) = setup();
        std::fs::write(
            root.join("src/run.js"),
            "let total = 0;\nfor (let i = 1; i <= 3; i += 1) {\n  total += i;\n}\nsetInterval(() => {}, 100);\n",
        )
        .unwrap();
        let started = body_of(
            &call_with(
                &state,
                "t-1",
                true,
                "saint_debug_start",
                json!({ "program": "src/run.js", "breakpoints": [{ "relativePath": "src/run.js", "line": 3, "hitCondition": "2" }] }),
            )
            .await,
        );
        let session = started["sessionId"].as_str().expect("session").to_string();
        let mut after = 0;
        loop {
            let polled = body_of(
                &call_with(
                    &state,
                    "t-1",
                    true,
                    "saint_debug_poll",
                    json!({ "sessionId": session, "after": after, "waitMs": 5000 }),
                )
                .await,
            );
            after = polled["sequence"].as_u64().unwrap_or(after);
            let events = polled["events"].as_array().cloned().unwrap_or_default();
            assert!(!events.is_empty(), "poll waited without events: {polled}");
            if events.iter().any(|e| e["event"] == "stopped") {
                break;
            }
        }
        let value = body_of(
            &call_with(
                &state,
                "t-1",
                true,
                "saint_debug_inspect",
                json!({ "sessionId": session, "action": "evaluate", "frameId": 0, "expression": "i" }),
            )
            .await,
        );
        assert_eq!(value["evaluation"]["value"], "2", "{value}");
        let foreign = call_with(
            &state,
            "t-ro",
            false,
            "saint_debug_poll",
            json!({ "sessionId": session }),
        )
        .await;
        assert_eq!(
            text_of(&foreign),
            "The debug session is not available to this connection."
        );
        let attach = call_with(
            &state,
            "t-1",
            true,
            "saint_debug_start",
            json!({ "request": "attach" }),
        )
        .await;
        assert_eq!(text_of(&attach), "Missing required argument \"port\".");
        body_of(
            &call_with(
                &state,
                "t-1",
                true,
                "saint_debug_control",
                json!({ "sessionId": session, "action": "disconnect" }),
            )
            .await,
        );
        let _ = std::fs::remove_dir_all(tmp);
    }
}
