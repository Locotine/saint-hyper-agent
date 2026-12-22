//! Claude dynamic workflows: what their script plans and how their agents are doing
//! (TypeScript `claudeWorkflowScript.ts` and `claudeWorkflowRuntime.ts`). Everything is best
//! effort: input that does not match only leaves the information out.

use std::{
    collections::{HashMap, HashSet},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::LazyLock,
};

use regex::Regex;
use serde_json::{json, Map, Value};

const PROMPT_PREVIEW_CHARS: usize = 400;
/// Larger transcripts and results are left alone.
const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
/// How much of a transcript one look reads; the rest is caught up later.
const MAX_CHUNK_BYTES: u64 = 512 * 1024;
const RECENT_TOOLS: usize = 3;
const MAX_LITERAL_DEPTH: usize = 32;

static META: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"export\s+const\s+meta\s*=").expect("static pattern"));
static AGENT_CALL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bagent\s*\(").expect("static pattern"));
static OPTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"\b(label|phase|model|effort)\s*:\s*(?:"((?:\\.|[^"\\])*)"|'((?:\\.|[^'\\])*)'|`((?:\\.|[^`\\])*)`)"#,
    )
    .expect("static pattern")
});
static RUN_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bwf_[a-z0-9-]{6,}\b").expect("static pattern"));
static SCRIPT_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(/[^\s"'`]+\.[a-z]{2,4})\b"#).expect("static pattern"));

fn text(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn preview(text: &str) -> String {
    text.trim().chars().take(PROMPT_PREVIEW_CHARS).collect()
}

// ---------------------------------------------------------------------------
// Script
// ---------------------------------------------------------------------------

/// Reads one literal of a script; anything computed is refused.
struct Literal<'a> {
    rest: &'a str,
}

impl<'a> Literal<'a> {
    fn skip_trivia(&mut self) {
        loop {
            self.rest = self.rest.trim_start();
            if let Some(comment) = self.rest.strip_prefix("//") {
                self.rest = comment.find('\n').map_or("", |end| &comment[end..]);
            } else if let Some(comment) = self.rest.strip_prefix("/*") {
                self.rest = comment.split_once("*/").map_or("", |(_, after)| after);
            } else {
                return;
            }
        }
    }

    fn eat(&mut self, token: char) -> bool {
        let Some(rest) = self.rest.strip_prefix(token) else {
            return false;
        };
        self.rest = rest;
        true
    }

    fn string(&mut self) -> Option<String> {
        let mut chars = self.rest.char_indices().peekable();
        let (_, quote) = chars
            .next()
            .filter(|(_, c)| matches!(c, '"' | '\'' | '`'))?;
        let mut out = String::new();
        while let Some((at, c)) = chars.next() {
            if c == quote {
                self.rest = &self.rest[at + c.len_utf8()..];
                return Some(out);
            }
            let interpolates = quote == '`' && c == '$';
            if interpolates && chars.peek().is_some_and(|(_, next)| *next == '{') {
                return None;
            }
            out.push(if c == '\\' { chars.next()?.1 } else { c });
        }
        None
    }

    fn key(&mut self) -> Option<String> {
        if self.rest.starts_with(['"', '\'', '`']) {
            return self.string();
        }
        let part = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '$');
        let end = self.rest.find(|c| !part(c)).unwrap_or(self.rest.len());
        let (key, rest) = self.rest.split_at(end);
        let starts_well = key.starts_with(|c: char| !c.is_ascii_digit());
        self.rest = rest;
        starts_well.then(|| key.to_string())
    }

    fn value(&mut self, depth: usize) -> Option<Value> {
        if depth == 0 {
            return None;
        }
        self.skip_trivia();
        if self.rest.starts_with(['"', '\'', '`']) {
            return self.string().map(Value::String);
        }
        if self.eat('[') {
            let mut items = Vec::new();
            loop {
                self.skip_trivia();
                if self.eat(']') {
                    return Some(Value::Array(items));
                }
                items.push(self.value(depth - 1)?);
                self.skip_trivia();
                self.eat(',');
            }
        }
        if self.eat('{') {
            let mut fields = Map::new();
            loop {
                self.skip_trivia();
                if self.eat('}') {
                    return Some(Value::Object(fields));
                }
                let key = self.key()?;
                self.skip_trivia();
                if !self.eat(':') {
                    return None;
                }
                fields.insert(key, self.value(depth - 1)?);
                self.skip_trivia();
                self.eat(',');
            }
        }
        for (word, value) in [
            ("true", json!(true)),
            ("false", json!(false)),
            ("null", Value::Null),
        ] {
            if let Some(rest) = self.rest.strip_prefix(word) {
                self.rest = rest;
                return Some(value);
            }
        }
        let number = |c: char| c.is_ascii_digit() || matches!(c, '-' | '.');
        let end = self.rest.find(|c| !number(c)).unwrap_or(self.rest.len());
        let (digits, rest) = self.rest.split_at(end);
        self.rest = rest;
        digits.parse::<f64>().ok().map(|number| json!(number))
    }
}

/// The arguments of the call whose `(` starts `source`, without comments.
fn call_arguments(source: &str) -> Option<String> {
    let mut out = String::new();
    let mut depth = 0;
    let mut quote = None;
    let mut chars = source.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(open) = quote {
            out.push(c);
            if c == '\\' {
                out.extend(chars.next());
            } else if c == open {
                quote = None;
            }
            continue;
        }
        match (c, chars.peek()) {
            ('"' | '\'' | '`', _) => quote = Some(c),
            ('/', Some('/')) => {
                while chars.next_if(|next| *next != '\n').is_some() {}
                out.push(' ');
                continue;
            }
            ('/', Some('*')) => {
                chars.next();
                loop {
                    if chars.next()? == '*' && chars.next_if_eq(&'/').is_some() {
                        break;
                    }
                }
                out.push(' ');
                continue;
            }
            ('(', _) => depth += 1,
            (')', _) => {
                depth -= 1;
                if depth == 0 {
                    return Some(out);
                }
            }
            _ => {}
        }
        out.push(c);
    }
    None
}

fn unescaped(raw: &str) -> String {
    let mut chars = raw.chars();
    let mut out = String::new();
    while let Some(c) = chars.next() {
        out.extend(if c == '\\' { chars.next() } else { Some(c) });
    }
    out
}

/// What `agent(...)` calls say about each label, for rows of agents that did not start yet.
fn agent_plans(script: &str) -> Map<String, Value> {
    let mut plans = Map::new();
    for call in AGENT_CALL.find_iter(script) {
        let Some(arguments) = call_arguments(&script[call.end() - 1..]) else {
            continue;
        };
        let mut options: HashMap<&str, String> = HashMap::new();
        for found in OPTION.captures_iter(&arguments) {
            let key = found.get(1).map_or("", |key| key.as_str());
            let raw = (2..=4).find_map(|group| found.get(group));
            let value = unescaped(raw.map_or("", |raw| raw.as_str()));
            let value = value.trim();
            if !value.is_empty() && !value.contains("${") && !options.contains_key(key) {
                options.insert(key, value.to_string());
            }
        }
        let options: HashMap<&str, String> = options;
        let Some(label) = options.get("label").cloned() else {
            continue;
        };
        let plan: Map<String, Value> = ["phase", "model", "effort"]
            .into_iter()
            .filter_map(|key| Some((key.to_string(), json!(options.get(key)?))))
            .collect();
        if !plan.is_empty() {
            plans.insert(label, Value::Object(plan));
        }
    }
    plans
}

/// The `task.started` fields a workflow's script tells.
pub(crate) fn script_fields(script: &str) -> Map<String, Value> {
    let mut out = Map::new();
    let meta = META.find(script).and_then(|found| {
        let mut literal = Literal {
            rest: &script[found.end()..],
        };
        literal.value(MAX_LITERAL_DEPTH)
    });
    if let Some(meta) = meta {
        if let Some(name) = text(&meta["name"]) {
            out.insert("workflowName".into(), json!(name));
        }
        let phases: Vec<Value> = meta["phases"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|phase| {
                let mut shown = json!({ "title": text(&phase["title"])? });
                if let Some(detail) = text(&phase["detail"]) {
                    shown["detail"] = json!(detail);
                }
                Some(shown)
            })
            .collect();
        if !phases.is_empty() {
            out.insert("workflowPhases".into(), json!(phases));
        }
    }
    let plans = agent_plans(script);
    let phases: Map<String, Value> = plans
        .iter()
        .filter_map(|(label, plan)| Some((label.clone(), plan.get("phase")?.clone())))
        .collect();
    if !phases.is_empty() {
        out.insert("workflowAgentPhases".into(), Value::Object(phases));
    }
    if !plans.is_empty() {
        out.insert("workflowAgentPlans".into(), Value::Object(plans));
    }
    out
}

/// The script of a workflow: what its task carries, else what its tool call was given.
pub(crate) fn script_of(task: &Value, input: Option<&Value>) -> Option<String> {
    if let Some(script) = text(&task["prompt"]) {
        return Some(script.to_string());
    }
    let input = input?;
    if let Some(script) = text(&input["script"]) {
        return Some(script.to_string());
    }
    read_bounded(Path::new(text(&input["scriptPath"])?))
}

// ---------------------------------------------------------------------------
// Launch and result
// ---------------------------------------------------------------------------

/// Where a launched workflow keeps its script and its agents' transcripts.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Launch {
    pub task_id: Option<String>,
    pub run_id: Option<String>,
    pub script_path: Option<String>,
    pub transcript_dir: Option<String>,
}

/// Reads the answer of a `Workflow` call: its structured result, or its text.
pub(crate) fn launch(structured: &Value, said: &str) -> Option<Launch> {
    let parsed = structured
        .as_str()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    let result = parsed.as_ref().unwrap_or(structured);
    let field = |key: &str| text(&result[key]).map(str::to_string);
    let known = result["taskType"].is_null() || result["taskType"] == "local_workflow";
    let (run_id, script_path) = (field("runId"), field("scriptPath"));
    if known && (run_id.is_some() || script_path.is_some()) {
        return Some(Launch {
            task_id: field("taskId"),
            run_id: run_id.filter(|id| RUN_ID.is_match(id)),
            script_path,
            transcript_dir: field("transcriptDir"),
        });
    }
    let run_id = RUN_ID.find(said).map(|id| id.as_str().to_string());
    let script_path = said
        .lines()
        .filter(|line| {
            let line = line.to_lowercase();
            line.contains("script") || line.contains("persisted")
        })
        .find_map(|line| Some(SCRIPT_PATH.captures(line)?[1].to_string()));
    (run_id.is_some() || script_path.is_some()).then(|| Launch {
        run_id,
        script_path,
        ..Launch::default()
    })
}

fn read_bounded(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_FILE_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// How each agent of a finished workflow ended, from the file Claude wrote.
fn finished_agents(output_file: &Path) -> Option<Vec<Value>> {
    let output: Value = serde_json::from_str(&read_bounded(output_file)?).ok()?;
    let agents: Vec<Value> = output["workflowProgress"]
        .as_array()?
        .iter()
        .filter(|entry| entry["type"] == "workflow_agent")
        .filter_map(|entry| {
            let mut agent = Map::new();
            agent.insert("label".into(), json!(text(&entry["label"])?));
            for key in [
                "phaseTitle",
                "agentId",
                "model",
                "effort",
                "state",
                "lastToolName",
            ] {
                if let Some(value) = text(&entry[key]) {
                    agent.insert(key.into(), json!(value));
                }
            }
            for key in ["phaseIndex", "tokens", "toolCalls", "durationMs"] {
                if let Some(value) = entry[key].as_i64() {
                    agent.insert(key.into(), json!(value));
                }
            }
            if let Some(prompt) = text(&entry["promptPreview"]) {
                agent.insert("promptPreview".into(), json!(preview(prompt)));
            }
            Some(Value::Object(agent))
        })
        .collect();
    (!agents.is_empty()).then_some(agents)
}

// ---------------------------------------------------------------------------
// Running workflows
// ---------------------------------------------------------------------------

/// A file that is read as it grows, whole lines at a time.
pub(crate) struct Tail {
    offset: u64,
    max_bytes: u64,
    /// It outgrew the limit.
    given_up: bool,
}

impl Default for Tail {
    fn default() -> Self {
        Self {
            max_bytes: MAX_FILE_BYTES,
            ..Self::growing_from(0)
        }
    }
}

impl Tail {
    /// Follows a file of any size from `offset`.
    pub fn growing_from(offset: u64) -> Self {
        Self {
            offset,
            max_bytes: u64::MAX,
            given_up: false,
        }
    }

    pub fn read(&mut self, path: &Path) -> Option<String> {
        if self.given_up {
            return None;
        }
        let mut file = std::fs::File::open(path).ok()?;
        let size = file.metadata().ok()?.len();
        if size > self.max_bytes {
            self.given_up = true;
        }
        if self.given_up || size <= self.offset {
            return None;
        }
        file.seek(SeekFrom::Start(self.offset)).ok()?;
        let mut chunk = Vec::new();
        file.take(MAX_CHUNK_BYTES).read_to_end(&mut chunk).ok()?;
        let end = chunk.iter().rposition(|byte| *byte == b'\n')?;
        self.offset += end as u64 + 1;
        Some(String::from_utf8_lossy(&chunk[..end]).into_owned())
    }
}

#[derive(Default)]
struct Agent {
    id: String,
    finished: bool,
    model: Option<String>,
    effort: Option<String>,
    tokens: u64,
    tool_calls: u64,
    recent_tools: Vec<String>,
    prompt: Option<String>,
    started_at: Option<String>,
    last_activity_at: Option<String>,
    seen_tools: HashSet<String>,
    transcript: Tail,
}

impl Agent {
    fn take_line(&mut self, line: &Value) {
        if let Some(at) = text(&line["timestamp"]) {
            self.started_at.get_or_insert_with(|| at.to_string());
            self.last_activity_at = Some(at.to_string());
        }
        let message = &line["message"];
        if line["type"] == "user" && self.prompt.is_none() {
            self.prompt = text(&message["content"]).map(preview);
        }
        if line["type"] != "assistant" {
            return;
        }
        if let Some(model) = text(&message["model"]) {
            self.model = Some(model.to_string());
        }
        if let Some(effort) = text(&line["effort"]) {
            self.effort = Some(effort.to_string());
        }
        let tokens: u64 = [
            "input_tokens",
            "output_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
        ]
        .iter()
        .filter_map(|key| message["usage"][*key].as_u64())
        .sum();
        if tokens > 0 {
            self.tokens = tokens;
        }
        for block in message["content"].as_array().into_iter().flatten() {
            let new = block["id"]
                .as_str()
                .map_or(true, |id| self.seen_tools.insert(id.to_string()));
            if block["type"] != "tool_use" || !new {
                continue;
            }
            self.tool_calls += 1;
            if let Some(name) = text(&block["name"]) {
                self.recent_tools.push(name.to_string());
                let extra = self.recent_tools.len().saturating_sub(RECENT_TOOLS);
                self.recent_tools.drain(..extra);
            }
        }
    }

    fn snapshot(&self, label: Option<&String>) -> Value {
        let state = if self.finished {
            "completed"
        } else {
            "running"
        };
        let mut out = json!({ "agentId": self.id, "state": state });
        for (key, value) in [
            ("label", label),
            ("model", self.model.as_ref()),
            ("effort", self.effort.as_ref()),
            ("promptPreview", self.prompt.as_ref()),
            ("startedAt", self.started_at.as_ref()),
            ("lastActivityAt", self.last_activity_at.as_ref()),
        ] {
            if let Some(value) = value {
                out[key] = json!(value);
            }
        }
        if self.tokens > 0 {
            out["tokens"] = json!(self.tokens);
        }
        if self.tool_calls > 0 {
            out["toolCalls"] = json!(self.tool_calls);
        }
        if !self.recent_tools.is_empty() {
            out["recentToolNames"] = json!(self.recent_tools);
        }
        out
    }
}

/// One running workflow.
#[derive(Default)]
struct Run {
    transcript_dir: Option<PathBuf>,
    journal: Tail,
    /// In the order they started, which is the order of `labels`.
    agents: Vec<Agent>,
    labels: Vec<String>,
    last: Vec<Value>,
}

impl Run {
    fn agent(&mut self, id: &str) -> &mut Agent {
        let at = self.agents.iter().position(|agent| agent.id == id);
        let at = at.unwrap_or_else(|| {
            self.agents.push(Agent {
                id: id.to_string(),
                ..Agent::default()
            });
            self.agents.len() - 1
        });
        &mut self.agents[at]
    }

    /// The agents, if anything about them changed since the last look.
    fn poll(&mut self) -> Option<Vec<Value>> {
        let dir = self.transcript_dir.clone()?;
        let lines = |text: Option<String>| -> Vec<Value> {
            let text = text.unwrap_or_default();
            let parsed = text.lines().map(serde_json::from_str);
            parsed.filter_map(Result::ok).collect()
        };
        for line in lines(self.journal.read(&dir.join("journal.jsonl"))) {
            // The id becomes a file name.
            let Some(id) = line["agentId"].as_str().filter(|id| is_file_name(id)) else {
                continue;
            };
            match line["type"].as_str() {
                Some("started") => {
                    self.agent(id);
                }
                Some("result") => self.agent(id).finished = true,
                _ => {}
            }
        }
        for agent in &mut self.agents {
            let path = dir.join(format!("agent-{}.jsonl", agent.id));
            for line in lines(agent.transcript.read(&path)) {
                agent.take_line(&line);
            }
        }
        let labels = self.labels.iter().map(Some).chain(std::iter::repeat(None));
        let agents = self.agents.iter().zip(labels);
        let now: Vec<Value> = agents.map(|(agent, label)| agent.snapshot(label)).collect();
        if now.is_empty() || now == self.last {
            return None;
        }
        self.last.clone_from(&now);
        Some(now)
    }
}

fn is_file_name(id: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    !id.is_empty() && !id.contains("..") && id.chars().all(plain)
}

/// The workflows of one turn, by task id.
#[derive(Default)]
pub(crate) struct Workflows {
    runs: HashMap<String, Run>,
    members: HashMap<String, String>,
}

impl Workflows {
    /// Takes a started task in: a workflow, or work that belongs to the only one running.
    /// Returns the workflow it is a member of.
    pub fn started(&mut self, task: &Value) -> Option<String> {
        let id = task["task_id"].as_str()?;
        if task["task_type"] == "local_workflow" {
            self.runs.insert(id.to_string(), Run::default());
            return None;
        }
        // Every Bash call is a task too, and a subagent already has its own row.
        let own_row = !task["tool_use_id"].is_null() && !task["subagent_type"].is_null();
        if task["task_type"] == "local_bash" || task["skip_transcript"] == true || own_row {
            return None;
        }
        let mut runs = self.runs.keys();
        let (Some(only), None) = (runs.next(), runs.next()) else {
            return None;
        };
        self.members.insert(id.to_string(), only.clone());
        Some(only.clone())
    }

    /// The workflow a task belongs to.
    pub fn workflow_of(&self, task_id: &str) -> Option<&String> {
        self.members.get(task_id)
    }

    /// Whether any workflow runs, so [`Self::poll`] has something to look at.
    pub fn any(&self) -> bool {
        self.runs.values().any(|run| run.transcript_dir.is_some())
    }

    /// A workflow's progress names its agents as `<phase>: <label>`, in the order they start.
    pub fn progress(&mut self, task_id: &str, description: &str) {
        let Some(run) = self.runs.get_mut(task_id) else {
            return;
        };
        let label = description
            .split_once(": ")
            .filter(|(phase, _)| !phase.is_empty())
            .map_or(description, |(_, label)| label)
            .trim();
        if !label.is_empty() && !run.labels.iter().any(|known| known == label) {
            run.labels.push(label.to_string());
        }
    }

    /// Notes where a launched workflow keeps its transcripts; returns its task.
    pub fn launched(&mut self, launch: &Launch) -> Option<String> {
        let id = launch.task_id.clone().or_else(|| {
            let mut runs = self.runs.keys();
            runs.next().filter(|_| runs.next().is_none()).cloned()
        })?;
        if let (Some(run), Some(dir)) = (self.runs.get_mut(&id), &launch.transcript_dir) {
            run.transcript_dir = Some(PathBuf::from(dir));
        }
        Some(id)
    }

    /// The agents of each workflow that changed: `(task, agents)`.
    pub fn poll(&mut self) -> Vec<(String, Vec<Value>)> {
        let runs = self.runs.iter_mut();
        runs.filter_map(|(id, run)| Some((id.clone(), run.poll()?)))
            .collect()
    }

    /// Ends a task. For a workflow, returns how its agents ended.
    pub fn finished(&mut self, line: &Value) -> Option<Vec<Value>> {
        let id = line["task_id"].as_str()?;
        self.members.remove(id);
        let run = self.runs.remove(id)?;
        let mut agents = finished_agents(Path::new(text(&line["output_file"])?))?;
        // Only the transcripts name the effort.
        for agent in agents.iter_mut().filter(|agent| agent["effort"].is_null()) {
            let known = run.agents.iter().find(|known| agent["agentId"] == known.id);
            if let Some(effort) = known.and_then(|known| known.effort.as_ref()) {
                agent["effort"] = json!(effort);
            }
        }
        Some(agents)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCRIPT: &str = r#"
export const meta = {
  name: 'audit', // the name
  phases: [{ title: "Find", detail: 'look' }, { title: `Fix` },],
  /* limits */ retries: 2,
}
const found = await agent(`Look (at ${x})`, { label: 'scan "a"', phase: 'Find', effort: 'low' })
// agent('no', { label: 'commented', phase: 'Find' })
await agent('go', { label: `fix ${name}`, phase: 'Fix' })
await agent('go', { label: 'plain' })
"#;

    #[test]
    fn a_script_tells_its_phases_and_agents() {
        let mut fields = script_fields(SCRIPT);
        // The commented call is found by its name, like in TypeScript.
        fields["workflowAgentPlans"]
            .as_object_mut()
            .unwrap()
            .remove("commented");
        assert_eq!(fields["workflowName"], "audit");
        assert_eq!(
            fields["workflowPhases"],
            json!([{ "title": "Find", "detail": "look" }, { "title": "Fix" }])
        );
        assert_eq!(
            fields["workflowAgentPlans"],
            json!({ "scan \"a\"": { "phase": "Find", "effort": "low" } })
        );
        assert!(script_fields("export const meta = { name: title }").is_empty());
        assert!(script_fields(&format!("export const meta = {}", "[".repeat(9_999))).is_empty());
    }

    #[test]
    fn a_launch_is_read_from_its_result_or_its_text() {
        let result = json!({ "runId": "wf_abc123", "scriptPath": "/s/a.js", "transcriptDir": "/t",
            "taskId": "w" });
        assert_eq!(
            launch(&result, "").unwrap().transcript_dir.as_deref(),
            Some("/t")
        );
        let said = "Started wf_abc123\nScript persisted to /s/a.js";
        let read = launch(&Value::Null, said).unwrap();
        assert_eq!(read.script_path.as_deref(), Some("/s/a.js"));
        assert_eq!(read.run_id.as_deref(), Some("wf_abc123"));
        assert_eq!(
            launch(&json!({ "taskType": "other", "runId": "wf_abc123" }), ""),
            None
        );
    }

    #[test]
    fn running_agents_are_read_from_their_transcripts() {
        let dir = std::env::temp_dir().join(format!("saint-wf-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, lines: &[Value]| {
            let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
            std::fs::write(dir.join(name), text).unwrap();
        };
        let started = |id: &str| json!({ "type": "started", "agentId": id });
        write("journal.jsonl", &[started("a1"), started("../../etc/x")]);
        let tool = json!({ "type": "tool_use", "id": "t", "name": "Read" });
        let usage = json!({ "input_tokens": 3, "output_tokens": 2 });
        let answer = json!({ "type": "assistant", "effort": "high", "timestamp": "2026-01-01",
            "message": { "model": "m", "usage": usage, "content": [tool, tool] } });
        let asked = json!({ "type": "user", "message": { "content": "Do it" } });
        write("agent-a1.jsonl", &[asked, answer]);

        let mut workflows = Workflows::default();
        workflows.started(&json!({ "task_id": "w", "task_type": "local_workflow" }));
        let member = json!({ "task_id": "m", "task_type": "remote" });
        assert_eq!(workflows.started(&member).as_deref(), Some("w"));
        workflows.progress("w", "Find: scan");
        let launch = Launch {
            transcript_dir: Some(dir.display().to_string()),
            ..Launch::default()
        };
        assert_eq!(workflows.launched(&launch).as_deref(), Some("w"));
        let (_, agents) = workflows.poll().remove(0);
        assert_eq!(
            agents,
            [
                json!({ "agentId": "a1", "label": "scan", "state": "running", "model": "m",
                "effort": "high", "tokens": 5, "toolCalls": 1, "recentToolNames": ["Read"],
                "promptPreview": "Do it", "startedAt": "2026-01-01",
                "lastActivityAt": "2026-01-01" })
            ]
        );
        assert!(workflows.poll().is_empty());

        let output = dir.join("out.json");
        let agent = json!({ "type": "workflow_agent", "label": "scan", "agentId": "a1",
            "state": "done", "tokens": 9 });
        std::fs::write(&output, json!({ "workflowProgress": [agent] }).to_string()).unwrap();
        let ended = json!({ "task_id": "w", "output_file": output });
        assert_eq!(
            workflows.finished(&ended).unwrap(),
            [
                json!({ "label": "scan", "agentId": "a1", "state": "done", "effort": "high",
                "tokens": 9 })
            ]
        );
        assert!(!workflows.any());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
