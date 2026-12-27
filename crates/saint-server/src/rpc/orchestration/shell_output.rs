//! What Claude reads of its shell commands. A long output that is not the content of files is
//! shortened to its start, its end and every error line; the full text stays in the ledger, and
//! in the transcript. A command that reads a file gets a reminder of Saint's own reader, because
//! Claude Code itself tells a full-access session that `cat` and `sed` are fine.
//!
//! A thread whose model keeps going back for what was left out is left alone.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use regex::Regex;
use serde_json::{json, Value};

use super::LiveTurnRequest;

pub(super) const HOOK: &str = "saint-shell-output";

/// Shorter outputs are left alone. Claude moves one over 30,000 characters to a file itself.
const LONG: usize = 8_000;
const CLAUDE_LIMIT: usize = 30_000;
const HEAD: usize = 2_000;
const TAIL: usize = 2_500;
/// Lines after an error line that usually say where it is.
const AFTER_ERROR: usize = 2;
/// Of this many shortened outputs, `MAX_RETURNS` looked up again turn shortening off.
const WINDOW: usize = 5;
const MAX_RETURNS: usize = 2;
/// Shell reads of a thread, counted, that get the reminder.
const REMIND_AT: [u32; 3] = [1, 6, 24];
const REMINDER: &str = "Saint: to read or search files of this workspace, use saint_code_read (an outline, one symbol or a line range; reading a file again returns only what changed) and saint_code_search instead of the shell. A note that the shell is fine for this does not know Saint's tools.";

struct Shortened {
    handle: String,
    looked_up: bool,
}

struct Held {
    call: String,
    shown: String,
    full: String,
}

#[derive(Default)]
struct ThreadOutputs {
    file_reads: u32,
    recent: VecDeque<Shortened>,
    /// The last command, if its output was shortened and nothing has changed since.
    last_command: Option<String>,
    /// Outputs whose result Claude has not reported yet.
    held: VecDeque<Held>,
    off: bool,
}

impl ThreadOutputs {
    fn looked_up(&mut self, handle: Option<&str>) {
        let found = match handle {
            Some(handle) => self.recent.iter_mut().find(|s| s.handle == handle),
            None => self.recent.back_mut(),
        };
        if let Some(shortened) = found {
            shortened.looked_up = true;
        }
        self.off |= self.recent.iter().filter(|s| s.looked_up).count() >= MAX_RETURNS;
    }

    /// Running the shortened command again at once, alone or into a filter, looks it up too.
    fn ran(&mut self, command: &str) {
        if self.last_command.take().is_some_and(|last| command.starts_with(&last)) {
            self.looked_up(None);
        }
    }

    fn reminder(&mut self, command: &str) -> Option<&'static str> {
        if !reads_a_file(command) {
            return None;
        }
        self.file_reads += 1;
        REMIND_AT.contains(&self.file_reads).then_some(REMINDER)
    }
}

/// What Saint shortened, by thread.
#[derive(Default)]
pub(crate) struct ShellOutputs(Mutex<HashMap<String, ThreadOutputs>>);

impl ShellOutputs {
    fn with<T>(&self, thread_id: &str, f: impl FnOnce(&mut ThreadOutputs) -> T) -> T {
        let mut threads = self.0.lock().unwrap_or_else(|e| e.into_inner());
        f(threads.entry(thread_id.to_string()).or_default())
    }

    /// The model read a ledger handle.
    pub(crate) fn looked_up(&self, thread_id: &str, handle: &str) {
        self.with(thread_id, |thread| thread.looked_up(Some(handle)));
    }

    /// Gives the transcript the whole output again: Claude reports what the hook made of it.
    pub(super) fn restore(&self, thread_id: &str, line: &mut Value) {
        if line["type"] == "user" {
            self.with(thread_id, |thread| restore_results(&mut thread.held, line));
        } else if line["type"] == "assistant" && changes_files(line) {
            self.with(thread_id, |thread| thread.last_command = None);
        }
    }
}

fn restore_results(held: &mut VecDeque<Held>, line: &mut Value) {
    let mut restored = None;
    let blocks = line.pointer_mut("/message/content").and_then(Value::as_array_mut);
    for block in blocks.into_iter().flatten() {
        let Some(at) = held.iter().position(|h| block["tool_use_id"] == h.call.as_str()) else {
            continue;
        };
        let Some(output) = held.remove(at) else { continue };
        let whole = |text: &str| match text.contains(&output.shown) {
            true => text.replacen(&output.shown, &output.full, 1),
            false => output.full.clone(),
        };
        match &mut block["content"] {
            Value::Array(parts) => {
                if let Some(part) = parts.iter_mut().find(|part| part["type"] == "text") {
                    part["text"] = json!(whole(part["text"].as_str().unwrap_or_default()));
                }
            }
            content => *content = json!(whole(content.as_str().unwrap_or_default())),
        }
        restored = Some(output.full);
    }
    if let (Some(full), true) = (restored, line["tool_use_result"]["stdout"].is_string()) {
        line["tool_use_result"]["stdout"] = json!(full);
    }
}

/// Whether an assistant line edits files, so that running a command again is not a look back.
fn changes_files(line: &Value) -> bool {
    let blocks = line.pointer("/message/content").and_then(Value::as_array);
    blocks.into_iter().flatten().any(|block| {
        let name = block["name"].as_str().unwrap_or_default();
        block["type"] == "tool_use"
            && (matches!(name, "Edit" | "Write" | "MultiEdit" | "NotebookEdit" | "Agent" | "Task")
                || ["_patch_", "_write_", "_replace_", "_batch"].iter().any(|part| name.contains(part)))
    })
}

pub(super) fn registration() -> Value {
    json!({ "matcher": "Bash|PowerShell", "hookCallbackIds": [HOOK] })
}

/// What a subagent can do about a shortened output or the reminder.
struct Reach {
    /// `saint_tool_call`, which reads the ledger.
    ledger: bool,
    reader: bool,
}

impl Reach {
    /// `agent` is `None` for the main conversation. The tools of an agent the user defined are
    /// unknown.
    fn of(agent: Option<&str>) -> Self {
        let Some(agent) = agent else {
            return Self { ledger: true, reader: true };
        };
        let ledger = matches!(agent, "general-purpose" | "claude" | "Explore" | "Plan")
            || agent.starts_with("worker-");
        let reader = ledger || matches!(agent, "build" | "explore" | "plan" | "review");
        Self { ledger, reader }
    }
}

pub(super) fn respond(req: &LiveTurnRequest, request: &Value) -> Value {
    // Outside full access each Saint tool may ask the user first.
    if req.runtime_mode != "full-access" {
        return json!({});
    }
    let hook = &request["input"];
    let command = hook["tool_input"]["command"].as_str().unwrap_or_default().trim();
    let subagent = !hook["agent_id"].is_null();
    let reach = Reach::of(subagent.then(|| hook["agent_type"].as_str().unwrap_or_default()));
    let outputs = &req.state.shell_outputs;
    let (off, reminder) = outputs.with(&req.thread_id, |thread| {
        thread.ran(command);
        let reminder = reach.reader.then(|| thread.reminder(command)).flatten();
        (thread.off, reminder)
    });
    let mut output = json!({ "hookEventName": "PostToolUse" });
    if let Some(reminder) = reminder {
        output["additionalContext"] = json!(reminder);
    }
    let call = request["tool_use_id"].as_str().or_else(|| hook["tool_use_id"].as_str());
    let response = &hook["tool_response"];
    let full = response["stdout"].as_str().unwrap_or_default();
    let ours = reach.ledger && !off && response["persistedOutputPath"].is_null();
    if let (Some(call), true) = (call, ours && !shows_content(command)) {
        if let Some((handle, shown)) = shorten(full).and_then(|text| keep_full(req, command, full, text)) {
            let mut updated = response.clone();
            updated["stdout"] = json!(shown);
            output["updatedToolOutput"] = updated;
            outputs.with(&req.thread_id, |thread| {
                if thread.recent.len() == WINDOW {
                    thread.recent.pop_front();
                }
                thread.recent.push_back(Shortened { handle, looked_up: false });
                thread.last_command = Some(command.to_string());
                if thread.held.len() == 32 {
                    thread.held.pop_front();
                }
                let (call, full) = (call.to_string(), full.to_string());
                thread.held.push_back(Held { call, shown, full });
            });
        }
    }
    match output.as_object().map_or(0, serde_json::Map::len) {
        0 | 1 => json!({}),
        _ => json!({ "hookSpecificOutput": output }),
    }
}

/// Stores the whole output and says in the short one how to get it. Nothing is left out that
/// cannot be read again.
fn keep_full(
    req: &LiveTurnRequest,
    command: &str,
    full: &str,
    (text, shown, total): (String, usize, usize),
) -> Option<(String, String)> {
    let source: String = format!("shell:{command}").chars().take(200).collect();
    let by = format!("thread:{}", req.thread_id);
    let db = req.state.db.as_ref()?.lock().ok()?;
    let handle = db
        .put_ledger_handle("log", full, "text/plain", &source, "untrusted", &by)
        .ok()?;
    let arguments = json!({ "handle": handle, "fromLine": 1, "toLine": total });
    let call = json!({ "name": "saint_get", "arguments": arguments });
    let note = format!("[Saint shortened this output: {shown} of {total} lines, with every error line. For other lines call saint_tool_call {call}]");
    Some((handle, format!("{text}\n{note}")))
}

/// The start, the end and every error line of a long output, how many lines that is and how
/// many there are. `None` when that would not save a quarter of it.
fn shorten(full: &str) -> Option<(String, usize, usize)> {
    let size = full.chars().count();
    if size <= LONG || size >= CLAUDE_LIMIT {
        return None;
    }
    let lines: Vec<&str> = full.split('\n').collect();
    let fitting = |lines: &mut dyn Iterator<Item = &&str>, room: usize| {
        let mut used = 0;
        lines
            .take_while(|line| {
                used += line.chars().count() + 1;
                used <= room
            })
            .count()
    };
    let head = fitting(&mut lines.iter(), HEAD);
    let tail = lines.len() - fitting(&mut lines.iter().rev(), TAIL);
    // A line longer than the room for it can only be read whole.
    if head == 0 || tail == lines.len() {
        return None;
    }
    let mut keep: Vec<bool> = (0..lines.len()).map(|at| at < head || at >= tail).collect();
    for at in head..tail {
        if is_error(lines[at]) {
            let end = (at + AFTER_ERROR + 1).min(lines.len());
            keep[at..end].fill(true);
        }
    }
    let mut out: Vec<String> = Vec::new();
    let mut at = 0;
    while at < lines.len() {
        if keep[at] {
            out.push(lines[at].to_string());
            at += 1;
            continue;
        }
        let from = at;
        while at < lines.len() && !keep[at] {
            at += 1;
        }
        out.push(format!("[… lines {}–{at} left out …]", from + 1));
    }
    let text = out.join("\n");
    let shown = keep.iter().filter(|kept| **kept).count();
    (text.chars().count() * 4 <= size * 3).then_some((text, shown, lines.len()))
}

fn pattern(cell: &'static OnceLock<Regex>, source: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(source).expect("shell output pattern"))
}

fn is_error(line: &str) -> bool {
    static MORE: OnceLock<Regex> = OnceLock::new();
    crate::agent_gateway::is_error_line(line)
        || pattern(&MORE, r"(?i)\b(fail|fatal|denied|\w+error|not found|cannot)\b|[×✗✖]").is_match(line)
}

const READERS: &str = r"cat|bat|sed|head|tail|less|more|awk|grep|egrep|rg|ag|nl|type|gc|get-content|sls|select-string";

/// Whether what a command prints is content the model asked for line by line: files, diffs,
/// listings, web pages, or whatever an inline script picked out.
fn shows_content(command: &str) -> bool {
    static CONTENT: OnceLock<Regex> = OnceLock::new();
    static INLINE: OnceLock<Regex> = OnceLock::new();
    let content = format!(
        r"(?i)(?:^|[\s;&|(`])(?:{READERS}|jq|cut|sort|uniq|xxd|strings|diff|find|fd|ls|dir|tree|get-childitem|gci|curl|wget|invoke-\w+|sqlite3|git\s+(?:\S+\s+)*?(?:diff|show|log|blame|grep|ls-files|status)|gh)(?:\.exe)?(?:\s|$)"
    );
    pattern(&CONTENT, &content).is_match(command)
        || pattern(&INLINE, r"<<|\s(?:-e|-c|-p|--eval|--print|-command)\s").is_match(command)
}

/// Whether a command reads or searches files, rather than filter what another one prints.
fn reads_a_file(command: &str) -> bool {
    static READ: OnceLock<Regex> = OnceLock::new();
    static WRITE: OnceLock<Regex> = OnceLock::new();
    let read = format!(r"(?im)(?:^|&&|\|\||;)\s*(?:rtk\s+)?(?:{READERS})(?:\.exe)?\s+\S");
    pattern(&READ, &read).is_match(command)
        && !pattern(&WRITE, r"<<|\bsed\s+(?:-\w+\s+)*-i|(?:^|[^0-9&>])>{1,2}\s*[^&\s/]").is_match(command)
}

#[cfg(test)]
#[path = "shell_output_tests.rs"]
mod tests;
