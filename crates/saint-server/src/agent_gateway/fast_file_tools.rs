//! Fast file tools (TypeScript `agentGateway/fastFileTools.ts`): hash-anchored reads with a
//! per-thread delta re-read, gitignore-aware search, anchor-based patches, atomic multi-file
//! replace, format-preserving JSON/JSONC/TOML patches, file writes and batching, on the
//! native engine in `saint-fast-tools`, which answers in the contract's wire shape.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

use saint_fast_tools::paths::normalize_workspace_path;
use saint_fast_tools::{FastToolsError, FAST_TOOLS_MAX_EDITS_PER_PATCH};
use serde_json::{json, Map, Value};

use super::tool_input::{read_bool, read_string};
use super::{load_tools, GatewayCaller, GatewayTool, ToolFailure, ToolGroup};
use crate::AppState;

type ToolResult = Result<Value, ToolFailure>;

const MAX_CACHED_THREADS: usize = 64;
const MAX_CACHED_FILES_PER_THREAD: usize = 64;
const MAX_CACHED_FILE_CHARS: usize = 256 * 1024;
const DELTA_MIN_FILE_LINES: usize = 12;
const DELTA_CONTEXT_LINES: usize = 2;
const BATCH_MAX_CALLS: usize = 20;
const BATCH_READ_CONCURRENCY: usize = 6;
/// How long a batch may work. Its caller stops waiting at `TOOL_CALL_LIMIT` and then learns nothing
/// about what was already written, so the batch answers well before that.
const BATCH_TIME: std::time::Duration = std::time::Duration::from_secs(330);
const BATCH_OUT_OF_TIME: &str = "Not run: the batch ran out of time. Run it in a call of its own.";
const MAX_NEW_DIAGNOSTICS: usize = 25;
/// Up to this size `saint_repo_map` returns the files themselves.
const SMALL_WORKSPACE_FILES: usize = 20;
const SMALL_WORKSPACE_BYTES: u64 = 12 * 1024;
/// The tools `saint_batch` runs, in TypeScript `baseTools` order.
const BATCHABLE: [&str; 10] = [
    "saint_repo_map",
    "saint_code_read",
    "saint_code_search",
    "saint_write_file",
    "saint_patch_lines",
    "saint_patch_symbol",
    "saint_replace_in_files",
    "saint_patch_json",
    "saint_run_check",
    super::shell_tool::NAME,
];

pub(super) fn tools() -> Vec<GatewayTool> {
    load_tools(include_str!("fast_file_tools.json"), ToolGroup::FastFile)
}

pub(super) async fn call(
    state: &Arc<AppState>,
    caller: &GatewayCaller,
    name: &str,
    args: &Value,
) -> ToolResult {
    if name == "saint_batch" {
        return batch(state, caller, args).await;
    }
    run_base(state, caller, name, args).await
}

async fn run_base(
    state: &Arc<AppState>,
    caller: &GatewayCaller,
    name: &str,
    args: &Value,
) -> ToolResult {
    // The shell prints paths in its own way, and the model passes them on.
    let printed = args["path"].as_str().and_then(super::shell_tool::windows_path);
    let named = printed.map(|path| {
        let mut args = args.clone();
        args["path"] = json!(path);
        args
    });
    let args = named.as_ref().unwrap_or(args);
    let mut result = match name {
        "saint_repo_map" => repo_map(state, caller, args).await,
        "saint_code_read" => code_read(state, caller, args).await,
        "saint_code_search" => code_search(state, caller, args).await,
        "saint_write_file" => write_file(state, caller, args).await,
        "saint_patch_lines" => patch_lines(state, caller, args).await,
        "saint_patch_symbol" => patch_symbol(state, caller, args).await,
        "saint_replace_in_files" => replace_in_files(state, caller, args).await,
        "saint_patch_json" => patch_json(state, caller, args).await,
        "saint_run_check" => run_check(state, caller, args).await,
        super::shell_tool::NAME => super::shell_tool::run(state, caller, args).await,
        other => Err(format!("Unknown Saint tool \"{other}\".").into()),
    }?;
    // A file outside the workspace was named by its whole path, and keeps that name.
    if let Some(path) = args["path"].as_str().filter(|path| std::path::Path::new(path).is_absolute()) {
        if result["path"].is_string() {
            result["path"] = json!(path);
        }
    }
    Ok(result)
}

// ---------------------------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------------------------

/// TypeScript `toToolError` for an engine failure.
fn fast_failure(error: FastToolsError) -> ToolFailure {
    ToolFailure::Text(format!("[{}] {}", error.code, error.message))
}

fn normalize(raw: &str) -> Result<String, ToolFailure> {
    normalize_workspace_path(raw).map_err(fast_failure)
}

/// Runs an engine call off the async runtime.
async fn engine<T: Send + 'static>(
    run: impl FnOnce() -> Result<T, FastToolsError> + Send + 'static,
) -> Result<T, ToolFailure> {
    tokio::task::spawn_blocking(run)
        .await
        .map_err(|e| ToolFailure::Text(e.to_string()))?
        .map_err(fast_failure)
}

/// Serializes an engine response to its contract JSON.
fn wire<T: serde::Serialize>(value: T) -> Result<Value, FastToolsError> {
    serde_json::to_value(value)
        .map_err(|e| FastToolsError::new("internal", format!("Serialize error: {e}")))
}

/// Decodes an engine request from its contract JSON.
fn request<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, FastToolsError> {
    serde_json::from_value(value)
        .map_err(|e| FastToolsError::new("invalid_input", format!("Invalid request: {e}")))
}

/// TypeScript `readIntArg`.
pub(super) fn read_int(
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

/// Inserts `value` under `key` when it is present.
fn put(target: &mut Value, key: &str, value: Option<impl Into<Value>>) {
    if let Some(value) = value {
        target[key] = value.into();
    }
}

/// TypeScript `resolveWorkspaceRoot`: the caller thread's workspace directory.
pub(super) fn require_workspace_cwd(state: &AppState, caller: &GatewayCaller) -> Result<String, ToolFailure> {
    let root = super::require_thread_shell(state, &caller.thread_id)
        .ok()
        .and_then(|thread| {
            let project_id = thread["projectId"].as_str()?.to_string();
            let project = super::visible_project(state, &project_id).ok()??;
            super::thread_write_tools::thread_workspace_cwd(&thread, &project)
        });
    root.ok_or_else(|| "This thread has no workspace directory.".into())
}

/// The file a call names: the directory the engine works in and the path below it. A session
/// that may run any command may also name a file outside the workspace, by its absolute path.
struct Target {
    cwd: String,
    path: String,
    /// No language server is started for a file of another project.
    in_workspace: bool,
}

fn target(state: &AppState, caller: &GatewayCaller, args: &Value) -> Result<Target, ToolFailure> {
    let raw = read_string(args, "path", true)?.unwrap_or_default();
    let given = std::path::Path::new(raw.trim());
    let inside = |cwd, path: &str| Ok(Target { cwd, path: normalize(path)?, in_workspace: true });
    if !given.is_absolute() {
        let path = normalize(&raw)?;
        return inside(require_workspace_cwd(state, caller)?, &path);
    }
    let cwd = require_workspace_cwd(state, caller)?;
    let allowed = super::caller_capabilities(state, caller).contains(&"workspace:write");
    // Looking at a path on another computer already connects to it.
    let remote = given.to_str().is_some_and(|path| path.starts_with(r"\\") || path.starts_with("//"));
    if remote && !allowed && !crate::client_access::is_path_within(std::path::Path::new(&cwd), given) {
        return inside(cwd, &raw);
    }
    // Where it leads, links included, as the system sees it; then also where it does not exist yet.
    let real = |path: &std::path::Path| {
        let exists = crate::client_access::real_path(path);
        exists.unwrap_or_else(|| crate::client_access::canonicalize_path(path))
    };
    let name = given.file_name().unwrap_or_default();
    let place = real(&given.parent().map(real).unwrap_or_default().join(name));
    let folder = place.parent().unwrap_or(&place);
    if let Ok(path) = place.strip_prefix(real(std::path::Path::new(&cwd))) {
        return inside(cwd, &path.to_string_lossy());
    }
    let claude = super::browser_tools::provider_of(state, caller).as_deref() == Some("claudeAgent");
    if allowed && claude && super::claude_rules::of(state, &caller.thread_id).files {
        return Err("The user has rules for your built-in file tools. Use those for files outside the workspace.".into());
    }
    let hidden = place.components().any(|part| part.as_os_str().eq_ignore_ascii_case(".git"));
    // The write makes the folders that do not exist yet.
    let base = folder.ancestors().find(|folder| folder.is_dir()).unwrap_or(folder);
    match base.to_str().filter(|_| allowed && !hidden && !name.is_empty()) {
        Some(cwd) => Ok(Target {
            cwd: cwd.to_string(),
            path: normalize(&place.strip_prefix(base).unwrap_or(&place).to_string_lossy())?,
            in_workspace: false,
        }),
        // Refuses it with the reason a relative path has to be given.
        None => inside(cwd, &raw),
    }
}

fn string_content(args: &Value) -> Result<String, ToolFailure> {
    args["content"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| "Argument \"content\" must be a string.".into())
}

// ---------------------------------------------------------------------------------------------
// Post-write verification (`fastTools/verify.ts`, `checkSyntaxTsFallback`)
// ---------------------------------------------------------------------------------------------

/// TypeScript `isLspEligiblePath`: `.js`, `.cjs`, `.mjs`, `.ts`, `.cts`, `.mts`, `.jsx`, `.tsx`.
fn is_lsp_eligible(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let Some((_, ext)) = lower.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext,
        "js" | "cjs" | "mjs" | "ts" | "cts" | "mts" | "jsx" | "tsx"
    )
}

/// Whether the types of this file mean anything. Plain JavaScript without a project file has none:
/// the language service would report every Node module and untyped object as an error.
fn has_types(cwd: &str, path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let script = [".js", ".cjs", ".mjs", ".jsx"].iter().any(|ext| lower.ends_with(ext));
    let mut folders = std::path::Path::new(path).ancestors().skip(1);
    !script
        || folders.any(|folder| {
            let folder = std::path::Path::new(cwd).join(folder);
            ["tsconfig.json", "jsconfig.json"].iter().any(|name| folder.join(name).is_file())
        })
}

/// TypeScript `utf16OffsetToLineCharacter`: 1-based line and character.
pub(super) fn utf16_line_character(contents: &str, offset: usize) -> (usize, usize) {
    let units: Vec<u16> = contents.encode_utf16().collect();
    let clamped = offset.min(units.len());
    let (mut line, mut line_start) = (1, 0);
    for (i, unit) in units.iter().enumerate().take(clamped) {
        if *unit == 10 {
            line += 1;
            line_start = i + 1;
        }
    }
    (line, clamped - line_start + 1)
}

/// How long a write waits for each answer of the language service. A large project takes many
/// seconds per file, and the agent's own type check covers what a write does not report.
const VERIFY_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);

/// TypeScript `snapshotFileDiagnostics`: the file's errors and warnings from the language
/// service. `None` when it did not answer (too slow, or it cannot run here, as on a computer
/// without Node): the caller must not report the types as checked.
async fn snapshot_diagnostics(
    state: &AppState,
    cwd: &str,
    relative_path: &str,
) -> Option<Vec<Value>> {
    if state.editor.is_behind() {
        return None;
    }
    let Ok(contents) =
        tokio::fs::read_to_string(std::path::Path::new(cwd).join(relative_path)).await
    else {
        return Some(Vec::new());
    };
    let payload = json!({
        "cwd": cwd,
        "relativePath": relative_path,
        "documents": [{ "relativePath": relative_path, "contents": contents, "version": 1 }],
        "operation": "diagnostics",
        "offset": 0,
        "length": 0,
    });
    let result = state
        .editor
        .request_within(payload, VERIFY_WAIT)
        .await
        .ok()?;
    let found = result["diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|d| matches!(d["severity"].as_str(), Some("error" | "warning")))
        .map(|d| {
            let start = d["start"].as_u64().unwrap_or(0) as usize;
            let (line, character) = utf16_line_character(&contents, start);
            json!({
                "severity": d["severity"],
                "code": d["code"],
                "line": line,
                "character": character,
                "message": d["message"],
            })
        })
        .collect();
    Some(found)
}

/// TypeScript `diffNewDiagnostics`: diagnostics not present before, compared as a
/// `(severity, code, message)` multiset so shifted lines do not look new.
fn diff_new_diagnostics(before: &[Value], after: &[Value]) -> Vec<Value> {
    let key = |d: &Value| format!("{}|{}|{}", d["severity"], d["code"], d["message"]);
    let mut counts: HashMap<String, usize> = HashMap::new();
    for diag in before {
        *counts.entry(key(diag)).or_default() += 1;
    }
    let mut added = Vec::new();
    for diag in after {
        match counts.get_mut(&key(diag)) {
            Some(remaining) if *remaining > 0 => *remaining -= 1,
            _ => {
                added.push(diag.clone());
                if added.len() >= MAX_NEW_DIAGNOSTICS {
                    break;
                }
            }
        }
    }
    added
}

/// TypeScript `checkSyntaxTsFallback` for a TS/JS file whose engine check passed: the
/// TypeScript parser's diagnostics. Without Node or a `typescript` package the built-in parser
/// answers, because the engine's own check only matches brackets. It also answers when the
/// language service is `busy`.
async fn ts_syntax(
    state: &AppState,
    busy: bool,
    cwd: &str,
    path: &str,
    text: String,
    engine_syntax: Value,
) -> Value {
    let language = engine_syntax["language"].as_str().unwrap_or("typescript");
    let payload = json!({
        "operation": "syntax",
        "cwd": cwd,
        "path": path,
        "language": language,
        "text": &text,
    });
    let answer = if busy {
        None
    } else {
        state.editor.request_within(payload, VERIFY_WAIT).await.ok()
    };
    match answer {
        Some(result) if result["checked"] == true => result,
        _ => super::syntax_check::check(path, language, text)
            .await
            .unwrap_or(engine_syntax),
    }
}

/// The verification steps around a write: diagnostics before, then the TypeScript syntax
/// fallback and the new diagnostics after.
struct Verification {
    lsp: bool,
    /// Whether to report type errors as well as syntax errors.
    types: bool,
    /// `None` when the language service was too busy to say.
    before: Option<Vec<Value>>,
}

impl Verification {
    async fn start(state: &AppState, cwd: &str, path: &str, verify: bool) -> Self {
        let lsp = verify && is_lsp_eligible(path);
        let types = lsp && has_types(cwd, path);
        let before = if types {
            snapshot_diagnostics(state, cwd, path).await
        } else {
            None
        };
        Self { lsp, types, before }
    }

    async fn finish(
        self,
        state: &AppState,
        cwd: &str,
        path: &str,
        written: Option<String>,
        mut syntax: Value,
        mut result: Value,
    ) -> Value {
        if self.lsp && syntax["ok"] == true {
            let text = match written {
                Some(text) => Some(text),
                None => tokio::fs::read_to_string(std::path::Path::new(cwd).join(path))
                    .await
                    .ok(),
            };
            if let Some(text) = text {
                syntax = ts_syntax(state, self.types && self.before.is_none(), cwd, path, text, syntax).await;
            }
        }
        result["syntax"] = syntax;
        if self.types {
            let after = match self.before {
                Some(_) => snapshot_diagnostics(state, cwd, path).await,
                None => None,
            };
            // Without both, no list: an empty one would say that the types were checked.
            match (self.before, after) {
                (Some(before), Some(after)) => {
                    result["newDiagnostics"] = Value::Array(diff_new_diagnostics(&before, &after));
                }
                _ => result["typesChecked"] = json!(false),
            }
        }
        result
    }
}

// ---------------------------------------------------------------------------------------------
// Per-thread read cache and anchored deltas
// ---------------------------------------------------------------------------------------------

#[derive(Clone)]
struct ReadSnapshot {
    etag: String,
    lines: Option<Vec<String>>,
}

type ThreadCache = VecDeque<(String, ReadSnapshot)>;

fn read_cache() -> &'static Mutex<VecDeque<(String, ThreadCache)>> {
    static CACHE: OnceLock<Mutex<VecDeque<(String, ThreadCache)>>> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

/// The previous full read of `key` in `thread_id`, if any. TypeScript reads without touching
/// the LRU position.
fn cached_read(thread_id: &str, key: &str) -> Option<ReadSnapshot> {
    let cache = read_cache().lock().ok()?;
    let (_, files) = cache.iter().find(|(id, _)| id == thread_id)?;
    files.iter().find(|(k, _)| k == key).map(|(_, s)| s.clone())
}

/// TypeScript `setThreadReadSnapshot`: least recently used threads and files drop first.
fn store_read(thread_id: &str, key: String, snapshot: ReadSnapshot) {
    let Ok(mut cache) = read_cache().lock() else {
        return;
    };
    let mut files = match cache.iter().position(|(id, _)| id == thread_id) {
        Some(index) => cache.remove(index).map(|(_, f)| f).unwrap_or_default(),
        None => VecDeque::new(),
    };
    files.retain(|(k, _)| *k != key);
    files.push_back((key, snapshot));
    if files.len() > MAX_CACHED_FILES_PER_THREAD {
        files.pop_front();
    }
    cache.push_back((thread_id.to_string(), files));
    if cache.len() > MAX_CACHED_THREADS {
        cache.pop_front();
    }
}

fn strip_anchor(line: &str) -> &str {
    line.split_once('|').map_or(line, |(_, code)| code)
}

/// TypeScript `computeAnchoredDelta`: changed lines with two lines of context and fresh
/// anchors, or `None` when that is not meaningfully smaller than the file.
fn anchored_delta(prev_lines: &[String], next_lines: &[String]) -> Option<(String, usize)> {
    if next_lines.len() < DELTA_MIN_FILE_LINES {
        return None;
    }
    let prev: Vec<&str> = prev_lines.iter().map(|l| strip_anchor(l)).collect();
    let next: Vec<&str> = next_lines.iter().map(|l| strip_anchor(l)).collect();
    let min_len = prev.len().min(next.len());
    let mut prefix = 0;
    while prefix < min_len && prev[prefix] == next[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < prev.len() - prefix
        && suffix < next.len() - prefix
        && prev[prev.len() - 1 - suffix] == next[next.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let old_end = prev.len() - suffix;
    let new_end = next.len() - suffix;
    if prefix == old_end && prefix == new_end {
        return None;
    }
    const LOOKAHEAD: usize = 16;
    let mut changed: Vec<usize> = Vec::new();
    let mut removed: Vec<(usize, Vec<String>)> = Vec::new();
    let remove_before =
        |at: usize, line: &str, removed: &mut Vec<(usize, Vec<String>)>| match removed
            .iter_mut()
            .find(|(i, _)| *i == at)
        {
            Some((_, list)) => list.push(line.to_string()),
            None => removed.push((at, vec![line.to_string()])),
        };
    let (mut oi, mut ni) = (prefix, prefix);
    while oi < old_end || ni < new_end {
        if oi < old_end && ni < new_end && prev[oi] == next[ni] {
            oi += 1;
            ni += 1;
            continue;
        }
        let mut matched = false;
        let mut dist = 1;
        while dist <= LOOKAHEAD && !matched {
            if ni + dist < new_end && oi < old_end && prev[oi] == next[ni + dist] {
                changed.extend(ni..ni + dist);
                ni += dist;
                matched = true;
            } else if oi + dist < old_end && ni < new_end && prev[oi + dist] == next[ni] {
                for line in &prev[oi..oi + dist] {
                    remove_before(ni, line, &mut removed);
                }
                oi += dist;
                matched = true;
            }
            dist += 1;
        }
        if !matched {
            if oi < old_end {
                remove_before(ni, prev[oi], &mut removed);
                oi += 1;
            }
            if ni < new_end {
                changed.push(ni);
                ni += 1;
            }
        }
    }
    let last = next_lines.len() - 1;
    let mut included = std::collections::BTreeSet::new();
    for &idx in &changed {
        included.extend(
            idx.saturating_sub(DELTA_CONTEXT_LINES)..=(idx + DELTA_CONTEXT_LINES).min(last),
        );
    }
    for (anchor, _) in &removed {
        // `anchor + 2 - 1` may run past the end; TypeScript's loop simply stops there.
        let end = (anchor + DELTA_CONTEXT_LINES).saturating_sub(1).min(last);
        let start = anchor.saturating_sub(DELTA_CONTEXT_LINES);
        if start <= end {
            included.extend(start..=end);
        }
    }
    let removed_at = |i: usize| removed.iter().find(|(at, _)| *at == i).map(|(_, l)| l);
    let mut out: Vec<String> = Vec::new();
    let mut prev_idx: Option<usize> = None;
    for &idx in &included {
        match prev_idx {
            Some(p) if idx > p + 1 => {
                out.push(format!("... ({} unchanged lines omitted) ...", idx - p - 1));
            }
            None if idx > 0 => out.push(format!("... ({idx} unchanged lines omitted) ...")),
            _ => {}
        }
        if let Some(lines) = removed_at(idx) {
            out.extend(lines.iter().map(|l| format!("- {l}")));
        }
        out.push(next_lines[idx].clone());
        prev_idx = Some(idx);
    }
    if let Some(lines) = removed_at(next_lines.len()) {
        out.extend(lines.iter().map(|l| format!("- {l}")));
    }
    if let Some(p) = prev_idx.filter(|p| *p < last) {
        out.push(format!("... ({} unchanged lines omitted) ...", last - p));
    }
    if out.is_empty() || out.len() >= next_lines.len() * 7 / 10 {
        return None;
    }
    let removed_count: usize = removed.iter().map(|(_, l)| l.len()).sum();
    let unique_changed = changed
        .iter()
        .collect::<std::collections::HashSet<_>>()
        .len();
    Some((out.join("\n"), unique_changed + removed_count))
}

/// Levenshtein distance over UTF-16 code units, like JavaScript `charCodeAt`.
fn levenshtein(a: &[u16], b: &[u16]) -> usize {
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0; b.len() + 1];
    for i in 1..=a.len() {
        curr[0] = i;
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            curr[j] = (prev[j] + 1).min(curr[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

fn js_lower(text: &str) -> String {
    text.to_lowercase()
}

/// `path.posix.basename` and the extension-stripped stem.
fn base_and_stem(path: &str) -> (String, String) {
    let base = path.rsplit('/').next().unwrap_or(path).to_string();
    // `replace(/\.[^.]+$/, "")`: drops a non-empty final extension.
    let stem = match base.rfind('.') {
        Some(i) if i + 1 < base.len() => base[..i].to_string(),
        _ => base.clone(),
    };
    (base, stem)
}

/// TypeScript `suggestClosestWorkspacePaths`: up to five workspace files whose name is
/// closest to a path that was not found.
fn suggest_paths(cwd: &str, requested: &str) -> Vec<String> {
    let Ok((_, files)) = saint_fast_tools::search::walk_workspace_files(cwd, None) else {
        return Vec::new();
    };
    let req_norm = js_lower(&requested.replace('\\', "/"));
    let (req_base, req_stem) = base_and_stem(&req_norm);
    let utf16 = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
    let (req_base16, req_norm16) = (utf16(&req_base), utf16(&req_norm));
    let len16 = |s: &str| s.encode_utf16().count();
    let mut scored: Vec<(String, f64)> = Vec::new();
    for file in files.iter().take(2_000) {
        let rel = &file.relative_path;
        let lower = js_lower(rel);
        let (base, stem) = base_and_stem(&lower);
        let mut score = 0.0;
        if base == req_base {
            score = 100.0;
        } else if stem == req_stem && len16(&req_stem) >= 2 {
            score = 85.0;
        } else if (base.contains(&req_stem) || req_base.contains(&stem))
            && len16(&base).min(len16(&req_base)) >= 3
        {
            score = 65.0;
        }
        if score == 0.0 && len16(&base).abs_diff(len16(&req_base)) <= 4 {
            let dist = levenshtein(&utf16(&base), &req_base16);
            let max_base = len16(&base).max(len16(&req_base));
            if max_base > 0 && dist <= 2.max(max_base * 4 / 10) {
                score = ((1.0 - dist as f64 / max_base as f64) * 70.0).round();
            }
        }
        if score == 0.0 && lower.ends_with(&req_norm) {
            score = 80.0;
        }
        if score > 0.0 {
            let full = levenshtein(&utf16(&lower), &req_norm16);
            let tie_break = 10usize.saturating_sub((full / 4).min(10));
            scored.push((rel.clone(), score + tie_break as f64 * 0.1));
        }
    }
    // TypeScript breaks ties with `localeCompare`; code-unit order approximates it.
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    scored.into_iter().take(5).map(|(p, _)| p).collect()
}

// ---------------------------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------------------------

/// TypeScript `saint_repo_map`.
async fn repo_map(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let glob = read_string(args, "glob", false)?;
    let focus_paths = match &args["focusPaths"] {
        Value::Null => None,
        Value::Array(items) if items.len() <= 20 => Some(
            items
                .iter()
                .enumerate()
                .map(|(i, item)| match item.as_str() {
                    Some(text) if !text.trim().is_empty() => normalize(text),
                    _ => Err(
                        format!("Argument \"focusPaths[{i}]\" must be a non-empty string.").into(),
                    ),
                })
                .collect::<Result<Vec<_>, _>>()?,
        ),
        _ => return Err("Argument \"focusPaths\" must be an array of at most 20 strings.".into()),
    };
    let budget = read_int(
        args,
        "budgetTokens",
        false,
        Some(200),
        Some(saint_fast_tools::FAST_TOOLS_MAX_REPO_MAP_BUDGET_TOKENS as i64),
    )?;
    let cwd = require_workspace_cwd(state, caller)?;
    let everything = glob.is_none()
        && focus_paths.is_none()
        && budget.map_or(true, |tokens| tokens >= SMALL_WORKSPACE_BYTES as i64 / 4);
    let root = cwd.clone();
    let mut req = json!({ "cwd": cwd });
    put(&mut req, "glob", glob);
    put(&mut req, "focusPaths", focus_paths);
    put(&mut req, "budgetTokens", budget);
    use saint_fast_tools::repomap::{execute_repo_map, small_workspace_files};
    let (mut result, small) = engine(move || {
        let small = if everything {
            small_workspace_files(&root, SMALL_WORKSPACE_FILES, SMALL_WORKSPACE_BYTES)?
        } else {
            None
        };
        Ok((wire(execute_repo_map(&request(req)?)?)?, small))
    })
    .await?;
    // The next step would be to read these files, which is one more round for the model.
    let mut files = Vec::new();
    for path in small.unwrap_or_default() {
        // A file that cannot be read now is still named by the map or found by a search.
        if let Ok(file) = code_read(state, caller, &json!({ "path": path })).await {
            files.push(file);
        }
    }
    if !files.is_empty() {
        if let Some(map) = result.as_object_mut() {
            map.remove("map");
        }
        result["files"] = json!(files);
    }
    Ok(result)
}

/// One engine read; a missing file suggests the closest workspace paths.
async fn engine_read(cwd: &str, req: Value) -> Result<Value, ToolFailure> {
    let (cwd, path) = (
        cwd.to_string(),
        req["path"].as_str().unwrap_or_default().to_string(),
    );
    tokio::task::spawn_blocking(move || {
        match saint_fast_tools::read::execute_read(&request(req)?).and_then(wire) {
            Err(error) if error.code == "not_found" => {
                let suggestions = suggest_paths(&cwd, &path);
                if suggestions.is_empty() {
                    Err(error)
                } else {
                    Err(FastToolsError::new(
                        "not_found",
                        format!(
                            "{} Did you mean: {}?",
                            error.message,
                            suggestions.join(", ")
                        ),
                    ))
                }
            }
            other => other,
        }
    })
    .await
    .map_err(|e| ToolFailure::Text(e.to_string()))?
    .map_err(fast_failure)
}

/// TypeScript `saint_code_read`.
async fn code_read(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let Target { cwd, path, .. } = target(state, caller, args)?;
    let mode = read_string(args, "mode", false)?.unwrap_or_else(|| "lines".into());
    if !matches!(mode.as_str(), "lines" | "outline" | "symbol") {
        return Err("Argument \"mode\" must be \"lines\", \"outline\", or \"symbol\".".into());
    }
    let start = read_int(args, "start", false, Some(1), None)?;
    let end = read_int(args, "end", false, Some(1), None)?;
    let symbol = read_string(args, "symbol", mode == "symbol")?;
    let if_none_match = read_string(args, "ifNoneMatch", false)?;
    let full = read_bool(args, "full")? == Some(true);
    // What a snippet reads was not shown to the model, so it neither uses nor fills the cache:
    // the next direct read would answer "unchanged" for a file the model never saw.
    let whole = mode == "lines" && start.is_none() && end.is_none();
    let cached = whole && super::IN_SNIPPET.try_with(|_| ()).is_err();
    let auto_delta = cached && if_none_match.is_none() && !full;
    let cache_key = format!("{cwd}\0{path}");
    let previous = if auto_delta {
        cached_read(&caller.thread_id, &cache_key)
    } else {
        None
    };
    let mut req = json!({ "cwd": cwd, "path": path, "mode": mode });
    put(&mut req, "start", start);
    put(&mut req, "end", end);
    put(&mut req, "symbol", symbol);
    put(
        &mut req,
        "ifNoneMatch",
        if_none_match
            .clone()
            .or_else(|| previous.as_ref().map(|p| p.etag.clone())),
    );
    let result = engine_read(&cwd, req).await?;
    if result["unchanged"] == true {
        let mut out = json!({
            "unchanged": true,
            "path": result["path"],
            "etag": result["etag"],
            "totalLines": result["totalLines"],
        });
        if previous.is_some() && if_none_match.is_none() {
            out["note"] = json!(
                "Unchanged since previous read in this thread. Pass full:true to re-read full content."
            );
        }
        return Ok(out);
    }
    if result["mode"] == "outline" {
        return Ok(json!({
            "path": result["path"],
            "etag": result["etag"],
            "totalLines": result["totalLines"],
            "language": result["language"],
            "imports": result["imports"],
            "symbols": result["symbols"],
        }));
    }
    let lines: Vec<String> = result["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l.as_str().map(str::to_string))
        .collect();
    if cached {
        // JavaScript string length counts UTF-16 units.
        let chars: usize = lines.iter().map(|l| l.encode_utf16().count() + 1).sum();
        let storable = result["truncated"] != true
            && result["startLine"] == 1
            && result["endLine"] == result["totalLines"]
            && chars <= MAX_CACHED_FILE_CHARS;
        store_read(
            &caller.thread_id,
            cache_key,
            ReadSnapshot {
                etag: result["etag"].as_str().unwrap_or_default().to_string(),
                lines: storable.then(|| lines.clone()),
            },
        );
        if let Some(prev_lines) = previous
            .and_then(|p| p.lines)
            .filter(|_| auto_delta && storable)
        {
            if let Some((content, changed)) = anchored_delta(&prev_lines, &lines) {
                return Ok(json!({
                    "path": result["path"],
                    "etag": result["etag"],
                    "totalLines": result["totalLines"],
                    "delta": true,
                    "changedLines": changed,
                    "content": content,
                }));
            }
        }
    }
    let mut out = json!({
        "path": result["path"],
        "etag": result["etag"],
        "totalLines": result["totalLines"],
        "startLine": result["startLine"],
        "endLine": result["endLine"],
        "truncated": result["truncated"],
    });
    if result["matchedSymbol"].is_object() {
        out["symbol"] = result["matchedSymbol"].clone();
    }
    if result["moreSymbols"].is_array() {
        out["moreSymbols"] = result["moreSymbols"].clone();
    }
    out["content"] = json!(lines.join("\n"));
    Ok(out)
}

/// TypeScript `saint_code_search`.
async fn code_search(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let query = read_string(args, "query", true)?.unwrap_or_default();
    let regex = read_bool(args, "regex")?;
    let case_sensitive = read_bool(args, "caseSensitive")?;
    let glob = read_string(args, "glob", false)?;
    let context = read_int(
        args,
        "context",
        false,
        Some(0),
        Some(saint_fast_tools::FAST_TOOLS_MAX_SEARCH_CONTEXT as i64),
    )?;
    let limit = read_int(
        args,
        "limit",
        false,
        Some(1),
        Some(saint_fast_tools::FAST_TOOLS_MAX_SEARCH_LIMIT as i64),
    )?;
    let cwd = require_workspace_cwd(state, caller)?;
    let mut req = json!({ "cwd": cwd, "query": query });
    put(&mut req, "regex", regex);
    put(&mut req, "caseSensitive", case_sensitive);
    put(&mut req, "glob", glob);
    put(&mut req, "context", context);
    put(&mut req, "limit", limit);
    let result =
        engine(move || wire(saint_fast_tools::search::execute_search(&request(req)?)?)).await?;
    let non_empty = |v: &Value| v.as_array().is_some_and(|a| !a.is_empty());
    // By file: a path in front of every line is most of what a broad search costs.
    let mut files = Map::new();
    for m in result["matches"].as_array().into_iter().flatten() {
        let path = m["path"].as_str().unwrap_or_default();
        let file = files.entry(path).or_insert_with(|| {
            let symbols = &result["symbols"][path];
            if symbols.is_null() {
                json!({ "matches": [] })
            } else {
                json!({ "symbols": symbols, "matches": [] })
            }
        });
        let line = format!(
            "{}#{}|{}",
            m["line"],
            m["hash"].as_str().unwrap_or_default(),
            m["text"].as_str().unwrap_or_default()
        );
        let entry = if !non_empty(&m["before"]) && !non_empty(&m["after"]) {
            json!(line)
        } else {
            let mut entry = json!({ "match": line });
            for key in ["before", "after"] {
                if non_empty(&m[key]) {
                    entry[key] = m[key].clone();
                }
            }
            entry
        };
        if let Some(matches) = file["matches"].as_array_mut() {
            matches.push(entry);
        }
    }
    Ok(json!({
        "totalMatches": result["totalMatches"],
        "truncated": result["truncated"],
        "filesSearched": result["filesSearched"],
        "files": files,
    }))
}

/// TypeScript `parseLineEditsArg`.
fn line_edits(args: &Value) -> Result<Vec<Value>, ToolFailure> {
    let raw = match &args["edits"] {
        Value::Array(items) if !items.is_empty() && items.len() <= FAST_TOOLS_MAX_EDITS_PER_PATCH => {
            items
        }
        _ => {
            return Err(format!(
                "Argument \"edits\" must be a non-empty array of at most {FAST_TOOLS_MAX_EDITS_PER_PATCH} edits."
            )
            .into())
        }
    };
    raw.iter()
        .enumerate()
        .map(|(index, item)| {
            if !item.is_object() {
                return Err(format!("Argument \"edits[{index}]\" must be an object.").into());
            }
            let Some(content) = item["content"].as_str() else {
                return Err(format!("Argument \"edits[{index}].content\" must be a string.").into());
            };
            if let Some(key) = ["start", "end", "after", "before"]
                .into_iter()
                .find(|key| item[*key].is_number())
            {
                return Err(format!("Argument \"edits[{index}].{key}\" must be the anchor text from saint_code_read, such as \"{}#a3\", not a bare line number. Read the lines again to get their anchors.", item[key]).into());
            }
            let anchor = |key: &str| {
                item[key]
                    .as_str()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_string)
            };
            let (start, after, before) = (anchor("start"), anchor("after"), anchor("before"));
            // Text, not an anchor: its spaces count.
            let old = item["old"].as_str().filter(|v| !v.is_empty()).map(str::to_string);
            let modes = [&start, &old, &after, &before].iter().filter(|m| m.is_some()).count();
            if modes != 1 {
                return Err(format!("Argument \"edits[{index}]\" must specify exactly one of \"start\" (replace), \"old\" (replace this text), \"after\" (insert after), or \"before\" (insert before).").into());
            }
            Ok(if let Some(start) = start {
                let mut edit = json!({ "start": start });
                put(&mut edit, "end", anchor("end"));
                edit["content"] = json!(content);
                edit
            } else if let Some(old) = old {
                json!({ "old": old, "content": content })
            } else if let Some(after) = after {
                json!({ "after": after, "content": content })
            } else {
                json!({ "before": before, "content": content })
            })
        })
        .collect()
}

/// TypeScript `saint_patch_lines`.
async fn patch_lines(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let Target { cwd, path, in_workspace } = target(state, caller, args)?;
    let etag = read_string(args, "etag", false)?;
    let verify = read_bool(args, "verify")? != Some(false) && in_workspace;
    let edits = line_edits(args)?;
    let verification = Verification::start(state, &cwd, &path, verify).await;
    let mut req = json!({ "cwd": cwd, "path": path });
    put(&mut req, "etag", etag);
    req["edits"] = json!(edits);
    let result = engine(move || {
        wire(saint_fast_tools::patch::execute_patch_lines(&request(
            req,
        )?)?)
    })
    .await?;
    if result["ok"] != true {
        return Ok(result);
    }
    let out = json!({
        "ok": true,
        "path": result["path"],
        "hunks": result["hunksApplied"],
        "linesAdded": result["linesAdded"],
        "linesRemoved": result["linesRemoved"],
        "newEtag": result["newEtag"],
    });
    Ok(verification
        .finish(state, &cwd, &path, None, result["syntax"].clone(), out)
        .await)
}

/// TypeScript `saint_patch_symbol`: replaces one named symbol's full span.
async fn patch_symbol(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let Target { cwd, path, in_workspace } = target(state, caller, args)?;
    let symbol = read_string(args, "symbol", true)?.unwrap_or_default();
    let content = string_content(args)?;
    let etag = read_string(args, "etag", false)?;
    let verify = read_bool(args, "verify")? != Some(false) && in_workspace;
    let read = engine_read(
        &cwd,
        json!({ "cwd": cwd, "path": path, "mode": "symbol", "symbol": symbol }),
    )
    .await?;
    let matched = &read["matchedSymbol"];
    if read["unchanged"] == true || read["mode"] != "symbol" || !matched.is_object() {
        return Err(format!("Unable to resolve symbol \"{symbol}\" in \"{path}\".").into());
    }
    if let Some(others) = read["otherSymbols"].as_array() {
        let others: Vec<&str> = others.iter().filter_map(Value::as_str).collect();
        return Err(format!(
            "Several symbols in \"{path}\" match \"{symbol}\": {} {}-{}, {}. Nothing was changed. Name one as Type.method, or use saint_patch_lines.",
            matched["name"].as_str().unwrap_or_default(),
            matched["startLine"],
            matched["endLine"],
            others.join(", ")
        )
        .into());
    }
    let current = read["etag"].as_str().unwrap_or_default();
    if let Some(etag) = etag.as_deref().filter(|e| *e != current) {
        return Ok(json!({
            "ok": false,
            "stale": true,
            "path": read["path"],
            "currentEtag": current,
            "reason": format!(
                "File \"{}\" changed on disk (expected ETag {etag}, current {current}).",
                read["path"].as_str().unwrap_or_default()
            ),
            "symbol": matched,
        }));
    }
    let lines = read["lines"].as_array().cloned().unwrap_or_default();
    if read["truncated"] == true || lines.is_empty() {
        return Err(format!(
            "Symbol \"{}\" spans too many lines ({}..{}); use saint_patch_lines for targeted edits.",
            matched["name"].as_str().unwrap_or_default(),
            matched["startLine"],
            matched["endLine"]
        )
        .into());
    }
    let anchor = |line: &Value| {
        let text = line.as_str().unwrap_or_default();
        text.split('|').next().unwrap_or(text).to_string()
    };
    let (start, end) = (anchor(&lines[0]), anchor(&lines[lines.len() - 1]));
    let verification = Verification::start(state, &cwd, &path, verify).await;
    let req = json!({
        "cwd": cwd,
        "path": path,
        "etag": current,
        "edits": [{ "start": start, "end": end, "content": content }],
    });
    let patched = engine(move || {
        wire(saint_fast_tools::patch::execute_patch_lines(&request(
            req,
        )?)?)
    })
    .await?;
    if patched["ok"] != true {
        return Ok(patched);
    }
    let out = json!({
        "ok": true,
        "path": patched["path"],
        "symbol": matched["name"],
        "replacedRange": { "startLine": matched["startLine"], "endLine": matched["endLine"] },
        "linesAdded": patched["linesAdded"],
        "linesRemoved": patched["linesRemoved"],
        "newEtag": patched["newEtag"],
    });
    Ok(verification
        .finish(state, &cwd, &path, None, patched["syntax"].clone(), out)
        .await)
}

/// TypeScript `saint_write_file`.
async fn write_file(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let Target { cwd, path, in_workspace } = target(state, caller, args)?;
    let content = string_content(args)?;
    let overwrite = read_bool(args, "overwrite")?;
    let create_dirs = read_bool(args, "createDirs")?;
    let etag = read_string(args, "etag", false)?;
    let verify = read_bool(args, "verify")? != Some(false) && in_workspace;
    let verification = Verification::start(state, &cwd, &path, verify).await;
    let mut req = json!({ "cwd": cwd, "path": path, "content": content });
    put(&mut req, "overwrite", overwrite);
    put(&mut req, "createDirs", create_dirs);
    put(&mut req, "etag", etag);
    let result =
        engine(move || wire(saint_fast_tools::write::execute_write_file(&request(req)?)?)).await?;
    if result["ok"] != true {
        return Ok(result);
    }
    let out = json!({
        "ok": true,
        "path": result["path"],
        "created": result["created"],
        "bytesWritten": result["bytesWritten"],
        "totalLines": result["totalLines"],
        "newEtag": result["newEtag"],
    });
    Ok(verification
        .finish(
            state,
            &cwd,
            &path,
            Some(content),
            result["syntax"].clone(),
            out,
        )
        .await)
}

/// TypeScript `saint_replace_in_files`.
async fn replace_in_files(
    state: &Arc<AppState>,
    caller: &GatewayCaller,
    args: &Value,
) -> ToolResult {
    let pattern = read_string(args, "pattern", true)?.unwrap_or_default();
    let Some(replacement) = args["replacement"].as_str().map(str::to_string) else {
        return Err("Argument \"replacement\" must be a string.".into());
    };
    let regex = read_bool(args, "regex")?;
    let case_sensitive = read_bool(args, "caseSensitive")?;
    let glob = read_string(args, "glob", false)?;
    let max_files = read_int(
        args,
        "maxFiles",
        true,
        Some(1),
        Some(saint_fast_tools::FAST_TOOLS_MAX_REPLACE_FILES as i64),
    )?;
    let expected = read_int(args, "expectedMatches", false, Some(0), None)?;
    let dry_run = read_bool(args, "dryRun")?;
    let cwd = require_workspace_cwd(state, caller)?;
    let mut req = json!({
        "cwd": cwd,
        "pattern": pattern,
        "replacement": replacement,
        "maxFiles": max_files,
    });
    put(&mut req, "regex", regex);
    put(&mut req, "caseSensitive", case_sensitive);
    put(&mut req, "glob", glob);
    put(&mut req, "expectedMatches", expected);
    put(&mut req, "dryRun", dry_run);
    engine(move || {
        wire(saint_fast_tools::replace::execute_replace_in_files(
            &request(req)?,
        )?)
    })
    .await
}

/// TypeScript `parseStructuredOpsArg`.
fn structured_ops(args: &Value) -> Result<Vec<Value>, ToolFailure> {
    let max = saint_fast_tools::FAST_TOOLS_MAX_STRUCTURED_OPS;
    let raw = match &args["ops"] {
        Value::Array(items) if !items.is_empty() && items.len() <= max => items,
        _ => {
            return Err(format!(
                "Argument \"ops\" must be a non-empty array of at most {max} operations."
            )
            .into())
        }
    };
    raw.iter()
        .enumerate()
        .map(|(index, item)| {
            let Some(record) = item.as_object() else {
                return Err(format!("Argument \"ops[{index}]\" must be an object.").into());
            };
            let op = record.get("op").and_then(Value::as_str);
            if !matches!(op, Some("set" | "remove")) {
                return Err(
                    format!("Argument \"ops[{index}].op\" must be \"set\" (creates or replaces the value) or \"remove\".").into(),
                );
            }
            let Some(pointer) = record.get("pointer").and_then(Value::as_str) else {
                return Err(format!(
                    "Argument \"ops[{index}].pointer\" must be a JSON Pointer string."
                )
                .into());
            };
            let mut out = Map::new();
            out.insert("op".into(), json!(op));
            out.insert("pointer".into(), json!(pointer));
            if op == Some("set") {
                let Some(value) = record.get("value") else {
                    return Err(format!(
                        "Argument \"ops[{index}].value\" is required for op \"set\"."
                    )
                    .into());
                };
                out.insert("value".into(), value.clone());
            }
            Ok(Value::Object(out))
        })
        .collect()
}

/// TypeScript `saint_patch_json`.
async fn patch_json(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let Target { cwd, path, .. } = target(state, caller, args)?;
    let etag = read_string(args, "etag", false)?;
    let format = read_string(args, "format", false)?;
    if format
        .as_deref()
        .is_some_and(|f| !matches!(f, "json" | "jsonc" | "toml"))
    {
        return Err("Argument \"format\" must be \"json\", \"jsonc\", or \"toml\".".into());
    }
    let ops = structured_ops(args)?;
    let mut req = json!({ "cwd": cwd, "path": path });
    put(&mut req, "etag", etag);
    put(&mut req, "format", format);
    req["ops"] = json!(ops);
    engine(move || {
        wire(saint_fast_tools::structured::execute_patch_structured(
            &request(req)?,
        )?)
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// saint_run_check
// ---------------------------------------------------------------------------------------------

const ALLOWED_CHECK_COMMANDS: [&str; 12] = [
    "bun", "bunx", "node", "cargo", "rustc", "npm", "npx", "pnpm", "vitest", "tsc", "tsgo",
    "oxlint",
];
const ALLOWED_CHECK_RUNNERS: [&str; 8] = [
    "auto",
    "vitest",
    "node-test",
    "tsc",
    "cargo",
    "oxlint",
    "bun",
    "generic",
];
const RUN_CHECK_MAX_ARGS: usize = 40;
const RUN_CHECK_MAX_ARG_CHARS: usize = 1_024;
const RUN_CHECK_DEFAULT_TIMEOUT_MS: i64 = 60_000;
const RUN_CHECK_MAX_TIMEOUT_MS: i64 = 300_000;
const RUN_CHECK_MAX_BUFFER_BYTES: usize = 4 * 1024 * 1024;
/// How long a killed check may keep its pipes open before its output is collected anyway.
const RUN_CHECK_KILL_DRAIN_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// TypeScript `resolveWorkspaceDirectory`: the real directory and its workspace-relative name.
fn resolve_workspace_directory(
    root: &str,
    subdir: Option<&str>,
) -> Result<(std::path::PathBuf, String), ToolFailure> {
    let canonical_root = std::fs::canonicalize(root).map_err(|_| {
        fast_failure(FastToolsError::new(
            "not_found",
            format!("Workspace root \"{root}\" does not exist."),
        ))
    })?;
    let subdir = match subdir {
        None | Some("" | "." | "./") => return Ok((canonical_root, ".".to_string())),
        Some(subdir) => normalize(subdir)?,
    };
    let candidate = canonical_root.join(&subdir);
    let real = match std::fs::canonicalize(&candidate) {
        Ok(real) => real,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(fast_failure(FastToolsError::new(
                "not_found",
                format!("Directory \"{subdir}\" does not exist."),
            )));
        }
        Err(e) => {
            return Err(fast_failure(FastToolsError::new(
                "internal",
                format!("Unable to resolve \"{subdir}\": {e}"),
            )));
        }
    };
    if !saint_fast_tools::paths::is_contained_path(&canonical_root, &real) {
        return Err(fast_failure(FastToolsError::new(
            "escapes_workspace",
            format!("Directory \"{subdir}\" resolves outside the thread workspace."),
        )));
    }
    if !real.is_dir() {
        return Err(fast_failure(FastToolsError::new(
            "invalid_input",
            format!("Path \"{subdir}\" is not a directory."),
        )));
    }
    Ok((real, subdir))
}

/// Reads a pipe to the end, keeping at most `RUN_CHECK_MAX_BUFFER_BYTES` (TypeScript
/// `outputMode: "truncate"`). Returns the kept bytes and whether any were dropped.
async fn read_capped<R: tokio::io::AsyncRead + Unpin>(mut pipe: R) -> (Vec<u8>, bool) {
    use tokio::io::AsyncReadExt;
    let mut kept = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 16 * 1024];
    loop {
        match pipe.read(&mut buf).await {
            Ok(0) | Err(_) => return (kept, truncated),
            Ok(n) => {
                let room = RUN_CHECK_MAX_BUFFER_BYTES.saturating_sub(kept.len());
                truncated |= n > room;
                kept.extend_from_slice(&buf[..n.min(room)]);
            }
        }
    }
}

struct CheckRun {
    stdout: String,
    stderr: String,
    code: Option<i32>,
    timed_out: bool,
    truncated: bool,
}

/// TypeScript `runProcess` with `allowNonZeroExit` and `outputMode: "truncate"`: argv only, no
/// shell, and the whole process tree is stopped on timeout.
async fn run_check_process(
    command: &str,
    args: &[String],
    cwd: &std::path::Path,
    timeout_ms: u64,
) -> Result<CheckRun, ToolFailure> {
    let label = std::iter::once(command)
        .chain(args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    let bin = saint_providers::generic_cli::resolve_binary_path(command)
        .ok_or_else(|| ToolFailure::from(format!("Command not found: {command}")))?;
    let mut cmd = crate::provider_runtime::build_spawn_command(&bin);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    // Its own process group, so a timeout kill reaches every process the check started.
    #[cfg(unix)]
    cmd.process_group(0);
    let (child, tree) = saint_providers::process_tree::spawn(&mut cmd).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ToolFailure::from(format!("Command not found: {command}"))
        } else {
            ToolFailure::from(format!("Failed to run {label}: {e}"))
        }
    })?;
    let mut running = super::shell_tool::Running { child, tree, ended: false };
    let stdout = running.child.stdout.take().map(|p| tokio::spawn(read_capped(p)));
    let stderr = running.child.stderr.take().map(|p| tokio::spawn(read_capped(p)));
    let (status, timed_out) = tokio::select! {
        status = running.child.wait() => (status.ok(), false),
        () = tokio::time::sleep(std::time::Duration::from_millis(timeout_ms)) => {
            crate::rpc::features::flow_gate::kill_gate_tree(&mut running.child, &running.tree);
            (running.child.wait().await.ok(), true)
        }
    };
    running.ended = true;
    let collect = |handle: Option<tokio::task::JoinHandle<(Vec<u8>, bool)>>| async move {
        let Some(handle) = handle else {
            return (String::new(), false);
        };
        let abort = handle.abort_handle();
        let (bytes, truncated) = if timed_out {
            // A grandchild outside the tree could keep the pipe open; do not wait on it forever.
            match tokio::time::timeout(RUN_CHECK_KILL_DRAIN_GRACE, handle).await {
                Ok(joined) => joined.unwrap_or_default(),
                Err(_) => {
                    abort.abort();
                    (Vec::new(), false)
                }
            }
        } else {
            handle.await.unwrap_or_default()
        };
        (String::from_utf8_lossy(&bytes).into_owned(), truncated)
    };
    let ((stdout, out_cut), (stderr, err_cut)) = tokio::join!(collect(stdout), collect(stderr));
    Ok(CheckRun {
        stdout,
        stderr,
        // A process stopped by a signal has no exit code, as in Node. Windows reports the code
        // we stopped it with instead.
        code: status.filter(|_| !timed_out).and_then(|s| s.code()),
        timed_out,
        truncated: out_cut || err_cut,
    })
}

/// The first `max` UTF-16 units of `text`, like JavaScript `slice(0, max)`.
fn utf16_prefix(text: &str, max: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().take(max).collect();
    String::from_utf16_lossy(&units)
}

/// Whether any text of a failure holds `expected`.
fn mentions(failure: &Value, expected: &str) -> bool {
    match failure {
        Value::String(text) => text.contains(expected),
        Value::Array(items) => items.iter().any(|item| mentions(item, expected)),
        Value::Object(fields) => fields.values().any(|item| mentions(item, expected)),
        _ => false,
    }
}

/// TypeScript `saint_run_check`.
async fn run_check(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    let command = read_string(args, "command", true)?
        .unwrap_or_default()
        .trim()
        .to_string();
    if !ALLOWED_CHECK_COMMANDS.contains(&command.as_str()) {
        return Err(format!(
            "Unsupported check command \"{command}\". Allowed: {}.",
            ALLOWED_CHECK_COMMANDS.join(", ")
        )
        .into());
    }
    let mut argv: Vec<String> = Vec::new();
    match &args["args"] {
        Value::Null => {}
        Value::Array(items) if items.len() <= RUN_CHECK_MAX_ARGS => {
            for (index, item) in items.iter().enumerate() {
                let Some(item) = item.as_str() else {
                    return Err(format!("Argument \"args[{index}]\" must be a string.").into());
                };
                if item.contains('\0') || item.encode_utf16().count() > RUN_CHECK_MAX_ARG_CHARS {
                    return Err(format!(
                        "Argument \"args[{index}]\" must not contain NUL bytes and must be <= {RUN_CHECK_MAX_ARG_CHARS} chars."
                    )
                    .into());
                }
                argv.push(item.to_string());
            }
        }
        _ => {
            return Err(format!(
                "Argument \"args\" must be an array of at most {RUN_CHECK_MAX_ARGS} strings."
            )
            .into());
        }
    }
    let cwd_subdir = read_string(args, "cwdSubdir", false)?;
    let runner = read_string(args, "runner", false)?.unwrap_or_else(|| "auto".to_string());
    if !ALLOWED_CHECK_RUNNERS.contains(&runner.as_str()) {
        return Err(format!(
            "Argument \"runner\" must be one of: {}.",
            ALLOWED_CHECK_RUNNERS.join(", ")
        )
        .into());
    }
    let timeout_ms = read_int(
        args,
        "timeoutMs",
        false,
        Some(1_000),
        Some(RUN_CHECK_MAX_TIMEOUT_MS),
    )?
    .unwrap_or(RUN_CHECK_DEFAULT_TIMEOUT_MS);
    let max_failures = read_int(args, "maxFailures", false, Some(1), Some(100))?;
    let expect_failure = read_string(args, "expectFailure", false)?;

    let root = require_workspace_cwd(state, caller)?;
    let (cwd, relative_dir) = resolve_workspace_directory(&root, cwd_subdir.as_deref())?;
    let started = std::time::Instant::now();
    let run = run_check_process(&command, &argv, &cwd, timeout_ms as u64).await?;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    let mut result = super::check_log::filter_check_log(&super::check_log::CheckLogInput {
        command: &command,
        args: &argv,
        stdout: &run.stdout,
        stderr: &run.stderr,
        exit_code: run.code,
        timed_out: run.timed_out,
        runner: &runner,
        max_failures,
    });
    let raw = match (run.stdout.is_empty(), run.stderr.is_empty()) {
        (false, false) => format!("{}\n{}", run.stdout, run.stderr),
        (false, true) => run.stdout.clone(),
        _ => run.stderr.clone(),
    };
    let full_log_lines = if raw.is_empty() {
        0
    } else {
        raw.replace("\r\n", "\n").split('\n').count()
    };
    // The handle is optional: a ledger failure leaves the summary without it, as in TypeScript.
    let handle = if raw.is_empty() {
        None
    } else {
        let provenance = if argv.is_empty() {
            format!("saint_run_check:{command}")
        } else {
            format!("saint_run_check:{command} {}", argv.join(" "))
        };
        let created_by = format!("thread:{}", caller.thread_id);
        super::automation_tools::db_read(state, |db| {
            db.put_ledger_handle(
                "log",
                &raw,
                "text/plain",
                &utf16_prefix(&provenance, 200),
                "untrusted",
                &created_by,
            )
        })
        .ok()
    };
    result["command"] = json!(command);
    result["cwd"] = json!(relative_dir);
    result["durationMs"] = json!(duration_ms);
    if run.truncated {
        result["outputTruncated"] = json!(true);
    }
    if run.code == Some(0) && super::check_log::ran_no_tests(&raw) {
        result["noTestsRan"] = json!(true);
    }
    if let Some(expected) = expect_failure {
        // The failures alone when the runner names them: a test's name is in its log either way.
        let named = result["failures"].as_array().filter(|failures| !failures.is_empty());
        let shown = named.map_or_else(
            || raw.contains(&expected),
            |failures| failures.iter().any(|failure| mentions(failure, &expected)),
        );
        let failed = run.code.is_some_and(|code| code != 0) && !run.timed_out;
        result["ok"] = json!(failed && shown);
        if failed && shown {
            result["failedAsExpected"] = json!(true);
        } else {
            let what = if failed { "failed for another reason" } else { "did not fail" };
            result["error"] = json!(format!("Expected a failure with \"{expected}\", but the check {what}."));
        }
    }
    if let Some(handle) = handle {
        result["fullLogHandle"] = json!(handle);
        result["fullLogLines"] = json!(full_log_lines);
    }
    Ok(result)
}

/// The capability a batched tool needs and whether it needs a live turn.
fn batch_rules(name: &str) -> (&'static str, bool) {
    match name {
        "saint_repo_map" | "saint_code_read" | "saint_code_search" => ("thread:read", false),
        _ => ("workspace:write", true),
    }
}

/// TypeScript `executeSubCall`: the same capability and active-turn checks as a direct call.
async fn sub_call(
    state: &Arc<AppState>,
    caller: &GatewayCaller,
    index: usize,
    tool: &str,
    args: &Value,
) -> Value {
    let (capability, needs_turn) = batch_rules(tool);
    let failed =
        |error: String| json!({ "index": index, "tool": tool, "ok": false, "error": error });
    if !super::caller_capabilities(state, caller).contains(&capability) {
        return failed(format!(
            "capability_denied: Tool \"{tool}\" requires \"{capability}\"."
        ));
    }
    if needs_turn {
        if let Err(error) = super::assert_caller_may_write(state, caller) {
            return failed(format!("{}: {}", error.code, error.message));
        }
    }
    match run_base(state, caller, tool, args).await {
        Ok(mut body) => {
            // Many writes in one batch: a check that found nothing needs no words.
            if let Some(body) = body.as_object_mut().filter(|_| needs_turn) {
                body.retain(|key, value| match key.as_str() {
                    "syntax" => value["ok"] != true,
                    "newDiagnostics" => value.as_array().map_or(true, |found| !found.is_empty()),
                    _ => true,
                });
            }
            let ok = body.get("ok") != Some(&Value::Bool(false));
            json!({ "index": index, "tool": tool, "ok": ok, "result": body })
        }
        Err(failure) => {
            let text = match failure {
                ToolFailure::Text(text) => text,
                ToolFailure::Gateway(error) => error.message,
            };
            failed(if text.is_empty() {
                "Tool error.".into()
            } else {
                text
            })
        }
    }
}

/// The files in the `newFiles` text of a batch: each starts with a line `==== path`. As text of
/// its own, code costs a model about an eighth fewer tokens than escaped inside `calls`.
fn new_files(text: &str) -> Result<Vec<(String, String)>, ToolFailure> {
    let mut files: Vec<(String, String)> = Vec::new();
    for line in text.split_inclusive('\n') {
        if let Some(path) = line.strip_prefix("==== ") {
            let path = path.trim().trim_end_matches("====").trim_end();
            files.push((path.to_string(), String::new()));
        } else if let Some((_, content)) = files.last_mut() {
            content.push_str(line);
        } else if !line.trim().is_empty() {
            return Err("Argument \"newFiles\" must start with a line `==== path/of/file`.".into());
        }
    }
    for (_, content) in &mut files {
        // The empty line that sets the next header apart is not part of the file.
        let end = content.trim_end_matches(['\n', '\r']).len();
        content.truncate(end);
        content.push('\n');
    }
    Ok(files)
}

async fn batch(state: &Arc<AppState>, caller: &GatewayCaller, args: &Value) -> ToolResult {
    batch_within(state, caller, args, BATCH_TIME).await
}

/// The arguments of a check or command that ends within `left`, and whether that is less than it asked for.
fn check_within(args: &Value, default: i64, left: std::time::Duration) -> (Value, bool) {
    let mut args = args.clone();
    let left = i64::try_from(left.as_millis()).unwrap_or(i64::MAX);
    // A limit that is no number is refused by the check itself.
    let asked = match &args["timeoutMs"] {
        Value::Null => Some(default),
        asked => asked.as_i64(),
    };
    let cut = asked.is_some_and(|asked| asked > left);
    if cut {
        args["timeoutMs"] = json!(left);
    }
    (args, cut)
}

/// TypeScript `saint_batch`: contiguous reads run as one parallel wave, writes run in order.
async fn batch_within(
    state: &Arc<AppState>,
    caller: &GatewayCaller,
    args: &Value,
    time: std::time::Duration,
) -> ToolResult {
    let started = std::time::Instant::now();
    let files = new_files(&read_string(args, "newFiles", false)?.unwrap_or_default())?;
    let none = Vec::new();
    let raw = match &args["calls"] {
        Value::Null if !files.is_empty() => &none,
        Value::Array(items)
            if items.len() + files.len() <= BATCH_MAX_CALLS
                && (!items.is_empty() || !files.is_empty()) =>
        {
            items
        }
        _ => {
            return Err(format!(
                "Argument \"calls\" must be a non-empty array of at most {BATCH_MAX_CALLS} calls, new files included."
            )
            .into())
        }
    };
    let mut calls: Vec<(usize, String, Value)> = files
        .into_iter()
        .enumerate()
        .map(|(index, (path, content))| {
            let arguments = json!({ "path": path, "content": content });
            (index, "saint_write_file".to_string(), arguments)
        })
        .collect();
    let written = calls.len();
    for (index, item) in raw.iter().enumerate() {
        if !item.is_object() {
            return Err(format!("Argument \"calls[{index}]\" must be an object.").into());
        }
        let tool = item["tool"].as_str().map(str::trim).unwrap_or_default();
        if !BATCHABLE.contains(&tool) {
            return Err(format!(
                "Unsupported batch tool \"{tool}\" at calls[{index}]. Allowed: {}.",
                // The shell is not in every session.
                BATCHABLE[..BATCHABLE.len() - 1].join(", ")
            )
            .into());
        }
        if !item["arguments"].is_object() {
            return Err(format!("Argument \"calls[{index}].arguments\" must be an object.").into());
        }
        calls.push((written + index, tool.to_string(), item["arguments"].clone()));
    }
    let has_write = calls
        .iter()
        .any(|(_, t, _)| batch_rules(t).0 != "thread:read");
    let stop_on_error = read_bool(args, "stopOnError")?.unwrap_or(has_write);
    let mut results: Vec<Value> = Vec::new();
    let mut aborted = false;
    let mut cursor = 0;
    while cursor < calls.len() {
        let left = time.saturating_sub(started.elapsed());
        // A check takes no limit below a second.
        let late = left < std::time::Duration::from_secs(1);
        if aborted || late {
            let (index, tool, _) = &calls[cursor];
            let mut skipped = json!({ "index": index, "tool": tool, "ok": false, "skipped": true });
            if late && !aborted {
                skipped["error"] = json!(BATCH_OUT_OF_TIME);
            }
            results.push(skipped);
            cursor += 1;
            continue;
        }
        if batch_rules(&calls[cursor].1).0 == "thread:read" {
            let start = cursor;
            while cursor < calls.len() && batch_rules(&calls[cursor].1).0 == "thread:read" {
                cursor += 1;
            }
            // TypeScript runs the wave with a concurrency of six; results keep call order.
            let mut wave: Vec<Value> = Vec::new();
            for chunk in calls[start..cursor].chunks(BATCH_READ_CONCURRENCY) {
                let mut pending = Vec::new();
                for (index, tool, args) in chunk {
                    pending.push(sub_call(state, caller, *index, tool, args));
                }
                wave.extend(futures_util::future::join_all(pending).await);
            }
            if stop_on_error && wave.iter().any(|r| r["ok"] != true) {
                aborted = true;
            }
            results.extend(wave);
            continue;
        }
        let (index, tool, args) = &calls[cursor];
        cursor += 1;
        let limit = match tool.as_str() {
            "saint_run_check" => Some(RUN_CHECK_DEFAULT_TIMEOUT_MS),
            super::shell_tool::NAME => Some(super::shell_tool::DEFAULT_TIMEOUT_MS),
            _ => None,
        };
        let result = if let Some(limit) = limit {
            let (args, cut) = check_within(args, limit, left);
            let mut result = sub_call(state, caller, *index, tool, &args).await;
            if cut && result["result"]["timedOut"] == true {
                result["error"] =
                    json!("Stopped early: the batch ran out of time. Run it in a call of its own.");
            }
            result
        } else {
            sub_call(state, caller, *index, tool, args).await
        };
        if stop_on_error && result["ok"] != true {
            aborted = true;
        }
        results.push(result);
    }
    let failed = results.iter().filter(|r| r["ok"] != true).count();
    let executed = results.iter().filter(|r| r["skipped"] != true).count();
    Ok(json!({ "ok": failed == 0, "executed": executed, "failed": failed, "results": results }))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::agent_gateway::flow_tools::tests::{body_of, running, text_of};

    pub(crate) fn setup() -> (Arc<AppState>, std::path::PathBuf, std::path::PathBuf) {
        let (state, tmp) = crate::rpc::features::tests::test_state();
        let root = tmp.join("ws");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let now = crate::rpc::features::now_iso();
        let db = state.db.as_ref().unwrap().lock().unwrap();
        db.upsert_project(
            "p-1",
            "project",
            "ws",
            &root.to_string_lossy(),
            None,
            "[]",
            false,
            None,
            &now,
            &now,
        )
        .unwrap();
        for (id, mode) in [("t-1", "full-access"), ("t-ro", "approval-required")] {
            db.upsert_thread(
                id,
                "p-1",
                "Caller",
                r#"{"provider":"codex","model":"gpt-5.4"}"#,
                mode,
                "default",
                None,
                None,
                "local",
                &now,
                &now,
            )
            .unwrap();
        }
        drop(db);
        running(&state, "t-1", "t-1:turn");
        running(&state, "t-ro", "t-ro:turn");
        (state, tmp, root)
    }

    pub(in crate::agent_gateway) async fn call_with(
        state: &Arc<AppState>,
        thread: &str,
        write: bool,
        name: &str,
        args: Value,
    ) -> Value {
        let caller = GatewayCaller {
            thread_id: thread.into(),
            turn_id: Some(format!("{thread}:turn")),
            workspace_write: write,
            background_turn: None,
        };
        crate::agent_gateway::call(state, Some(&caller), name, args)
            .await
            .expect("gateway tool")
    }

    fn numbered(count: usize, changed: &[(usize, &str)]) -> String {
        (1..=count)
            .map(|i| {
                changed
                    .iter()
                    .find(|(n, _)| *n == i)
                    .map_or(format!("line {i}"), |(_, t)| t.to_string())
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    }

    #[tokio::test]
    async fn the_map_of_a_small_workspace_brings_its_files() {
        let (state, tmp, root) = setup();
        std::fs::write(root.join("README.md"), "# Shop\n").unwrap();
        std::fs::write(root.join(".env"), "KEY=secret\n").unwrap();
        std::fs::write(root.join("src/a.js"), "export const a = 1;\n").unwrap();
        let ask = |args: Value| call_with(&state, "t-1", true, "saint_repo_map", args);
        let map = body_of(&ask(json!({})).await);
        let files = map["files"].as_array().unwrap();
        let paths: Vec<_> = files.iter().filter_map(|file| file["path"].as_str()).collect();
        assert!(paths.contains(&"README.md") && paths.contains(&"src/a.js"), "{map}");
        assert!(!map.to_string().contains("secret"), "{map}");
        let content = files.iter().find(|file| file["path"] == "src/a.js").unwrap();
        assert!(content["content"].as_str().unwrap().ends_with("|export const a = 1;"), "{map}");
        // A part of it, and a workspace that is not small, get the map alone.
        let part = body_of(&ask(json!({ "glob": "src/**" })).await);
        assert!(part["files"].is_null() && part["map"].is_string(), "{part}");
        let long = "// text\n".repeat(SMALL_WORKSPACE_BYTES as usize / 8 + 1);
        std::fs::write(root.join("src/b.js"), long).unwrap();
        let large = body_of(&ask(json!({})).await);
        assert!(large["files"].is_null() && large["map"].is_string(), "{large}");
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn a_batch_writes_new_files_from_plain_text_before_its_calls() {
        let (state, tmp, root) = setup();
        let batch = |thread: &'static str, args: Value| {
            let state = state.clone();
            async move { call_with(&state, thread, thread == "t-1", "saint_batch", args).await }
        };
        let text = "==== src/a.js\nexport const a = \"\\n\";\n\n==== docs/b.md\n# B\n\nText\n";
        let read = json!([{ "tool": "saint_code_read", "arguments": { "path": "src/a.js" } }]);
        let done = body_of(&batch("t-1", json!({ "newFiles": text, "calls": read })).await);
        assert_eq!((&done["ok"], &done["executed"]), (&json!(true), &json!(3)), "{done}");
        let file = |path: &str| std::fs::read_to_string(root.join(path)).unwrap();
        assert_eq!(file("src/a.js"), "export const a = \"\\n\";\n");
        assert_eq!(file("docs/b.md"), "# B\n\nText\n");
        assert_eq!(done["results"][2]["index"], 2);
        assert!(done["results"][2].to_string().contains("export const a"), "{done}");
        // An existing file, a path outside the workspace and a read-only session are refused.
        for text in ["==== src/a.js\nx\n", "==== ../out.js\nx\n"] {
            let refused = body_of(&batch("t-1", json!({ "newFiles": text })).await);
            assert_eq!(refused["ok"], false, "{refused}");
        }
        let denied = batch("t-ro", json!({ "newFiles": "==== src/c.js\nx\n" })).await;
        assert!(text_of(&denied).contains("capability_denied"));
        assert!(!root.join("src/c.js").exists() && file("src/a.js").starts_with("export"));
        assert!(text_of(&batch("t-1", json!({ "newFiles": "x\n" })).await).contains("must start"));
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn plain_javascript_has_types_only_with_a_project_file() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_str().unwrap();
        std::fs::create_dir_all(dir.path().join("app/src")).unwrap();
        assert!(has_types(cwd, "app/src/a.ts"));
        assert!(!has_types(cwd, "app/src/a.mjs"));
        std::fs::write(dir.path().join("app/jsconfig.json"), "{}").unwrap();
        assert!(has_types(cwd, "app/src/a.mjs") && !has_types(cwd, "b.js"));
    }

    #[tokio::test]
    async fn reads_repeat_as_unchanged_or_anchored_deltas_per_thread() {
        let (state, tmp, root) = setup();
        std::fs::write(root.join("notes.txt"), numbered(30, &[])).unwrap();
        let read = || {
            call_with(
                &state,
                "t-1",
                true,
                "saint_code_read",
                json!({ "path": "./notes.txt" }),
            )
        };
        let first = body_of(&read().await);
        assert_eq!(first["startLine"], 1);
        assert_eq!(first["totalLines"], 30);
        assert!(first["content"].as_str().unwrap().contains("|line 30"));
        let again = body_of(&read().await);
        assert_eq!(again["unchanged"], true);
        assert_eq!(
            again["note"],
            "Unchanged since previous read in this thread. Pass full:true to re-read full content."
        );
        std::fs::write(root.join("notes.txt"), numbered(30, &[(15, "CHANGED")])).unwrap();
        let delta = body_of(&read().await);
        assert_eq!(delta["delta"], true, "{delta}");
        assert_eq!(delta["changedLines"], 2);
        let content = delta["content"].as_str().unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines[0], "... (12 unchanged lines omitted) ...");
        assert_eq!(lines[3], "- line 15");
        assert!(
            lines[4].starts_with("15#") && lines[4].ends_with("|CHANGED"),
            "{content}"
        );
        assert_eq!(
            lines.last().unwrap(),
            &"... (13 unchanged lines omitted) ..."
        );
        // Another thread has its own cache; full:true skips the delta.
        assert!(body_of(
            &call_with(
                &state,
                "t-ro",
                false,
                "saint_code_read",
                json!({ "path": "notes.txt" })
            )
            .await
        )["content"]
            .is_string());
        assert!(body_of(
            &call_with(
                &state,
                "t-1",
                true,
                "saint_code_read",
                json!({ "path": "notes.txt", "full": true })
            )
            .await
        )["content"]
            .is_string());

        let missing = call_with(
            &state,
            "t-1",
            true,
            "saint_code_read",
            json!({ "path": "note.txt" }),
        )
        .await;
        assert_eq!(missing["isError"], true);
        assert!(text_of(&missing).starts_with("[not_found] "), "{missing}");
        assert!(
            text_of(&missing).ends_with("Did you mean: notes.txt?"),
            "{missing}"
        );
        assert_eq!(
            text_of(
                &call_with(
                    &state,
                    "t-1",
                    true,
                    "saint_code_read",
                    json!({ "path": "../x" })
                )
                .await
            ),
            "[escapes_workspace] Expected a safe workspace-relative file path, received \"../x\"."
        );
        assert_eq!(
            text_of(
                &call_with(
                    &state,
                    "t-1",
                    true,
                    "saint_code_read",
                    json!({ "path": "notes.txt", "start": 0 })
                )
                .await
            ),
            "Argument \"start\" must be >= 1."
        );
        let found = body_of(
            &call_with(
                &state,
                "t-1",
                true,
                "saint_code_search",
                json!({ "query": "line 2", "limit": 1 }),
            )
            .await,
        );
        assert!(
            found["files"]["notes.txt"]["matches"][0]
                .as_str()
                .unwrap()
                .starts_with("2#"),
            "{found}"
        );
        assert!(found["files"]["notes.txt"].get("symbols").is_none(), "{found}");
        std::fs::write(root.join("a.rs"), "fn a() {\n    needle();\n}\n").unwrap();
        let query = json!({ "query": "needle" });
        let found = body_of(&call_with(&state, "t-1", true, "saint_code_search", query).await);
        assert_eq!(found["files"]["a.rs"]["symbols"], json!(["a 1-3"]));
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn writes_need_a_full_access_session_and_patch_by_anchor() {
        let (state, tmp, root) = setup();
        let ro: Vec<String> = crate::agent_gateway::definitions(
            &state,
            Some(&GatewayCaller {
                thread_id: "t-ro".into(),
                turn_id: None,
                workspace_write: false,
                background_turn: None,
            }),
        )
        .iter()
        .map(|d| d["name"].as_str().unwrap().to_string())
        .collect();
        assert!(ro.contains(&"saint_batch".to_string()));
        assert!(!ro.contains(&"saint_write_file".to_string()));
        let denied = call_with(
            &state,
            "t-ro",
            false,
            "saint_write_file",
            json!({ "path": "a.rs", "content": "" }),
        )
        .await;
        assert!(text_of(&denied).contains("capability_denied"), "{denied}");

        let written = body_of(
            &call_with(
                &state,
                "t-1",
                true,
                "saint_write_file",
                json!({ "path": "src/lib.rs", "content": "pub fn one() -> u8 {\n    1\n}\n" }),
            )
            .await,
        );
        assert_eq!(written["ok"], true);
        assert_eq!(written["created"], true);
        assert!(
            written.get("newDiagnostics").is_none(),
            "only TS/JS files get diagnostics"
        );
        let refused = body_of(
            &call_with(
                &state,
                "t-1",
                true,
                "saint_write_file",
                json!({ "path": "src/lib.rs", "content": "" }),
            )
            .await,
        );
        assert_eq!(refused["ok"], false, "{refused}");

        let read = body_of(
            &call_with(
                &state,
                "t-1",
                true,
                "saint_code_read",
                json!({ "path": "src/lib.rs" }),
            )
            .await,
        );
        let second = read["content"]
            .as_str()
            .unwrap()
            .lines()
            .nth(1)
            .unwrap()
            .split('|')
            .next()
            .unwrap()
            .to_string();
        let patched = body_of(
            &call_with(&state, "t-1", true, "saint_patch_lines", json!({ "path": "src/lib.rs", "etag": read["etag"], "edits": [{ "start": second, "content": "    2" }] })).await,
        );
        assert_eq!(patched["ok"], true, "{patched}");
        assert_eq!(patched["hunks"], 1);
        assert!(std::fs::read_to_string(root.join("src/lib.rs"))
            .unwrap()
            .contains("    2"));
        let stale = body_of(
            &call_with(&state, "t-1", true, "saint_patch_lines", json!({ "path": "src/lib.rs", "etag": read["etag"], "edits": [{ "start": second, "content": "    3" }] })).await,
        );
        let by_text = json!({ "path": "src/lib.rs", "edits": [{ "old": "    2", "content": "    4" }] });
        let by_text = body_of(&call_with(&state, "t-1", true, "saint_patch_lines", by_text).await);
        assert_eq!(by_text["ok"], true, "{by_text}");
        assert_eq!(stale["ok"], false);
        assert_eq!(
            text_of(&call_with(&state, "t-1", true, "saint_patch_lines", json!({ "path": "src/lib.rs", "edits": [{ "start": "1#aa", "after": "1#aa", "content": "" }] })).await),
            "Argument \"edits[0]\" must specify exactly one of \"start\" (replace), \"old\" (replace this text), \"after\" (insert after), or \"before\" (insert before)."
        );
        // A bare line number is named as the mistake it is.
        assert!(
            text_of(&call_with(&state, "t-1", true, "saint_patch_lines", json!({ "path": "src/lib.rs", "edits": [{ "start": 2, "content": "" }] })).await)
                .contains("not a bare line number")
        );

        let symbol = body_of(
            &call_with(&state, "t-1", true, "saint_patch_symbol", json!({ "path": "src/lib.rs", "symbol": "one", "content": "pub fn one() -> u8 {\n    9\n}" })).await,
        );
        assert_eq!(symbol["ok"], true, "{symbol}");
        assert_eq!(
            symbol["replacedRange"],
            json!({ "startLine": 1, "endLine": 3 })
        );

        let twice = "impl A {\n    fn new() {}\n}\nimpl B {\n    fn new() {}\n}\n";
        std::fs::write(root.join("src/twice.rs"), twice).unwrap();
        let patch = |symbol: &str| json!({ "path": "src/twice.rs", "symbol": symbol, "content": "    fn new() -> u8 { 1 }" });
        let refused =
            text_of(&call_with(&state, "t-1", true, "saint_patch_symbol", patch("new")).await);
        assert!(refused.contains("A.new 2-2, B.new 5-5"), "{refused}");
        assert_eq!(
            std::fs::read_to_string(root.join("src/twice.rs")).unwrap(),
            twice
        );
        let one =
            body_of(&call_with(&state, "t-1", true, "saint_patch_symbol", patch("B.new")).await);
        assert_eq!(one["replacedRange"]["startLine"], 5, "{one}");

        std::fs::write(
            root.join("package.json"),
            "{\n  // keep\n  \"name\": \"a\"\n}\n",
        )
        .unwrap();
        let json_patch = body_of(
            &call_with(&state, "t-1", true, "saint_patch_json", json!({ "path": "package.json", "format": "jsonc", "ops": [{ "op": "set", "pointer": "/version", "value": "1.0.0" }] })).await,
        );
        assert_ne!(json_patch["ok"], false, "{json_patch}");
        assert!(std::fs::read_to_string(root.join("package.json"))
            .unwrap()
            .contains("// keep"));
        assert_eq!(
            text_of(
                &call_with(
                    &state,
                    "t-1",
                    true,
                    "saint_patch_json",
                    json!({ "path": "package.json", "ops": [{ "op": "set", "pointer": "/x" }] })
                )
                .await
            ),
            "Argument \"ops[0].value\" is required for op \"set\"."
        );

        let preview = body_of(
            &call_with(
                &state,
                "t-1",
                true,
                "saint_replace_in_files",
                json!({ "pattern": "pub fn", "replacement": "fn", "maxFiles": 5 }),
            )
            .await,
        );
        assert!(preview.is_object(), "{preview}");
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn a_batch_runs_reads_together_and_checks_each_write() {
        let (state, tmp, root) = setup();
        std::fs::write(root.join("a.txt"), "alpha\n").unwrap();
        let batch = body_of(
            &call_with(
                &state,
                "t-ro",
                false,
                "saint_batch",
                json!({ "calls": [
                { "tool": "saint_code_read", "arguments": { "path": "a.txt" } },
                { "tool": "saint_code_search", "arguments": { "query": "alpha" } },
                { "tool": "saint_write_file", "arguments": { "path": "b.txt", "content": "b" } },
                { "tool": "saint_code_read", "arguments": { "path": "a.txt" } },
            ] }),
            )
            .await,
        );
        assert_eq!(batch["ok"], false);
        assert_eq!(batch["executed"], 3);
        assert_eq!(batch["failed"], 2);
        let results = batch["results"].as_array().unwrap();
        assert_eq!(results[0]["ok"], true);
        assert_eq!(results[1]["result"]["totalMatches"], 1);
        assert_eq!(
            results[2]["error"],
            "capability_denied: Tool \"saint_write_file\" requires \"workspace:write\"."
        );
        assert_eq!(
            results[3],
            json!({ "index": 3, "tool": "saint_code_read", "ok": false, "skipped": true })
        );
        assert!(!root.join("b.txt").exists());
        assert_eq!(
            text_of(&call_with(&state, "t-1", true, "saint_batch", json!({ "calls": [{ "tool": "saint_batch", "arguments": {} }] })).await),
            "Unsupported batch tool \"saint_batch\" at calls[0]. Allowed: saint_repo_map, saint_code_read, saint_code_search, saint_write_file, saint_patch_lines, saint_patch_symbol, saint_replace_in_files, saint_patch_json, saint_run_check."
        );
        // An edit and its check fit in one call.
        let checked = body_of(
            &call_with(
                &state,
                "t-1",
                true,
                "saint_batch",
                json!({ "calls": [
                    { "tool": "saint_write_file", "arguments": { "path": "c.txt", "content": "c" } },
                    { "tool": "saint_run_check", "arguments": { "command": "cargo", "args": ["--version"] } },
                ] }),
            )
            .await,
        );
        assert_eq!(checked["ok"], true, "{checked}");
        assert_eq!(checked["results"][1]["result"]["summary"], "cargo: ok");
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn a_batch_answers_before_its_caller_stops_waiting() {
        use std::time::Duration;
        assert!(BATCH_TIME < crate::rpc::server_and_provider::mcp::TOOL_CALL_LIMIT);
        assert!(BATCH_TIME.as_millis() as i64 >= RUN_CHECK_MAX_TIMEOUT_MS);
        let left = Duration::from_secs(90);
        assert_eq!(check_within(&json!({}), RUN_CHECK_DEFAULT_TIMEOUT_MS, left), (json!({}), false));
        assert_eq!(
            check_within(&json!({ "timeoutMs": 300_000 }), RUN_CHECK_DEFAULT_TIMEOUT_MS, left),
            (json!({ "timeoutMs": 90_000 }), true)
        );

        let (state, tmp, root) = setup();
        let caller = GatewayCaller {
            thread_id: "t-1".into(),
            turn_id: Some("t-1:turn".into()),
            workspace_write: true,
            background_turn: None,
        };
        let write = |path: &str| json!({ "tool": "saint_write_file", "arguments": { "path": path, "content": "x" } });
        let run = |calls: Value, time: Duration| {
            let (state, caller) = (&state, &caller);
            async move {
                let done = batch_within(state, caller, &json!({ "calls": calls }), time).await;
                done.unwrap_or_else(|_| panic!("the batch was refused"))
            }
        };
        let none = run(json!([write("late.txt")]), Duration::ZERO).await;
        assert_eq!(none["results"][0]["error"], BATCH_OUT_OF_TIME, "{none}");
        assert!(!root.join("late.txt").exists());

        if saint_providers::generic_cli::resolve_binary_path("node").is_some() {
            let check = json!({ "tool": "saint_run_check", "arguments": {
                "command": "node", "args": ["-e", "setInterval(() => {}, 1000)"], "timeoutMs": 300_000 } });
            let calls = json!([write("first.txt"), check, write("last.txt")]);
            let part = run(calls, Duration::from_secs(4)).await;
            let results = &part["results"];
            assert_eq!(results[0]["ok"], true, "{part}");
            assert_eq!(results[1]["result"]["timedOut"], true, "{part}");
            assert!(
                results[1]["error"]
                    .as_str()
                    .unwrap()
                    .starts_with("Stopped early"),
                "{part}"
            );
            assert_eq!(results[2]["skipped"], true, "{part}");
            assert!(root.join("first.txt").exists() && !root.join("last.txt").exists());
        }
        let _ = std::fs::remove_dir_all(tmp);
    }
    #[tokio::test]
    async fn typescript_writes_report_parser_errors_and_new_diagnostics() {
        let (state, tmp, _root) = setup();
        let write = |path: String| {
            let args = json!({ "path": path, "content": "export const value: number = ;\n" });
            call_with(&state, "t-1", true, "saint_write_file", args)
        };
        // The language service can take longer than a write waits until it is warm.
        let mut written = Value::Null;
        for n in 0..40 {
            written = body_of(&write(format!("src/a{n}.ts")).await);
            let parsed = &written["syntax"]["errors"][0]["message"] == "Expression expected.";
            if parsed && written["newDiagnostics"].is_array() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        assert_eq!(written["ok"], true, "{written}");
        assert_eq!(written["syntax"]["ok"], false, "{written}");
        assert_eq!(
            written["syntax"]["errors"][0]["message"],
            "Expression expected."
        );
        assert!(written["newDiagnostics"].is_array(), "{written}");
        assert!(written.get("typesChecked").is_none(), "{written}");

        // While the language service is busy, a write does not wait for it and says so.
        let busy = state.editor.keep_busy().await;
        let written = body_of(&write("src/b.ts".into()).await);
        assert_eq!(written["ok"], true, "{written}");
        assert_eq!(written["syntax"]["ok"], false, "{written}");
        assert_eq!(written["typesChecked"], false, "{written}");
        assert!(written.get("newDiagnostics").is_none(), "{written}");
        // The next write does not wait at all.
        let asked = tokio::time::Instant::now();
        let written = body_of(&write("src/c.ts".into()).await);
        assert!(asked.elapsed() < VERIFY_WAIT, "{written}");
        drop(busy);
        assert!(!state.editor.is_behind());
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn run_check_runs_allowlisted_commands_and_stores_the_full_log() {
        let (state, tmp, _root) = setup();
        let check = |args: Value| call_with(&state, "t-1", true, "saint_run_check", args);
        assert_eq!(
            text_of(&check(json!({ "command": "sh", "args": ["-c", "true"] })).await),
            "Unsupported check command \"sh\". Allowed: bun, bunx, node, cargo, rustc, npm, npx, pnpm, vitest, tsc, tsgo, oxlint."
        );
        assert_eq!(
            text_of(&check(json!({ "command": "cargo", "cwdSubdir": "missing" })).await),
            "[not_found] Directory \"missing\" does not exist."
        );
        assert!(
            text_of(&check(json!({ "command": "cargo", "cwdSubdir": "../x" })).await)
                .starts_with("[escapes_workspace]")
        );
        let denied = call_with(
            &state,
            "t-ro",
            false,
            "saint_run_check",
            json!({ "command": "cargo" }),
        )
        .await;
        assert!(text_of(&denied).contains("capability_denied"), "{denied}");

        let ok = body_of(&check(json!({ "command": "cargo", "args": ["--version"] })).await);
        assert_eq!(ok["ok"], true, "{ok}");
        assert_eq!(ok["runner"], "cargo");
        assert_eq!(ok["summary"], "cargo: ok");
        assert_eq!(ok["cwd"], ".");
        assert_eq!(ok["fullLogLines"], 2, "{ok}");
        let handle = ok["fullLogHandle"]
            .as_str()
            .expect("log handle")
            .to_string();
        assert!(handle.starts_with("log:"));
        let stored = state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .get_ledger_handle(&handle, None, None)
            .unwrap()
            .expect("stored log");
        assert_eq!(stored["provenance"], "saint_run_check:cargo --version");
        assert_eq!(stored["taint"], "untrusted");

        if saint_providers::generic_cli::resolve_binary_path("node").is_some() {
            let failed = body_of(
                &check(json!({
                    "command": "node",
                    "args": ["-e", "console.error('Error: boom'); process.exit(3)"],
                }))
                .await,
            );
            assert_eq!(failed["ok"], false, "{failed}");
            assert_eq!(failed["exitCode"], 3);
            assert_eq!(failed["runner"], "generic");
            assert_eq!(failed["summary"], "Error: boom");
            // A test that has to fail before the fix, and only for the reason that was named.
            let expect = |code: &str, text: &str| {
                check(json!({ "command": "node", "args": ["-e", code], "expectFailure": text }))
            };
            let boom = "console.error('Error: boom'); process.exit(3)";
            let red = body_of(&expect(boom, "boom").await);
            assert_eq!((&red["ok"], &red["failedAsExpected"]), (&json!(true), &json!(true)), "{red}");
            for (code, why) in [(boom, "for another reason"), ("console.log('other')", "did not fail")] {
                let wrong = body_of(&expect(code, "other").await);
                assert_eq!(wrong["ok"], false, "{wrong}");
                assert!(wrong["error"].as_str().unwrap().contains(why), "{wrong}");
            }
            let slow = body_of(
                &check(json!({
                    "command": "node",
                    "args": ["-e", "setInterval(() => {}, 1000)"],
                    "timeoutMs": 1000,
                }))
                .await,
            );
            assert_eq!(slow["timedOut"], true, "{slow}");
            assert_eq!(slow["exitCode"], Value::Null);
            assert_eq!(slow["summary"], "timed out: command failed (no output)");
        }
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn diagnostics_and_suggestions_follow_typescript() {
        let d = |code: i64, line: i64| json!({ "severity": "error", "code": code, "message": "m", "line": line });
        assert_eq!(
            diff_new_diagnostics(&[d(1, 1)], &[d(1, 9), d(1, 10), d(2, 1)]),
            vec![d(1, 10), d(2, 1)]
        );
        assert_eq!(utf16_line_character("a\n😀b", 4), (2, 3));
        assert!(is_lsp_eligible("x/a.MTS") && !is_lsp_eligible("a.json"));
        assert_eq!(
            base_and_stem(".gitignore"),
            (".gitignore".into(), "".into())
        );
        assert_eq!(base_and_stem("src/a.b.ts"), ("a.b.ts".into(), "a.b".into()));
        assert_eq!(levenshtein(&[1, 2, 3], &[1, 3]), 1);
    }
}
