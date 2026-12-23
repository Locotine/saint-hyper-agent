//! Claude Code discovery over the CLI control protocol.
//!
//! The TypeScript server read commands, agents, and models from the Claude Agent SDK, whose
//! `supportedCommands()`/`supportedModels()`/`supportedAgents()` return the CLI's `initialize`
//! control response. This module runs the same handshake against a temporary `claude` process
//! and maps the response the way the TS adapter did (`mapSupportedCommands`,
//! `mapClaudeModelInfo`, `claudeModelCapabilities`, `getProviderOptionDescriptors`).

use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// CLI arguments for a discovery-only session: plan mode, the same setting sources a chat
/// session loads, and nothing persisted.
pub const PROBE_ARGS: &[&str] = &[
    "--output-format",
    "stream-json",
    "--input-format",
    "stream-json",
    "--verbose",
    "--permission-mode",
    "plan",
    "--setting-sources",
    "user,project,local",
    "--no-session-persistence",
];

const INITIALIZE_REQUEST_ID: &str = "saint-discovery-initialize";
const USAGE_REQUEST_ID: &str = "saint-discovery-usage";

/// How long a session that may have renewed its login lives on. The renewed refresh token works
/// once; stopping Claude before it is stored would leave the saved login dead.
const LOGIN_SETTLE: Duration = Duration::from_secs(10);

/// Spawns `cmd` (already carrying binary, args, env and cwd), sends the `initialize` control
/// request, and returns the control response payload. The process tree is always stopped.
pub async fn run_initialize_probe(
    cmd: tokio::process::Command,
    timeout: Duration,
) -> Result<Value, String> {
    let line = initialize_request_line();
    run_probe(cmd, &line, INITIALIZE_REQUEST_ID, timeout, Duration::ZERO).await
}

/// Asks a session that sends no prompt what is left of the account's limits.
pub async fn run_usage_probe(
    cmd: tokio::process::Command,
    timeout: Duration,
) -> Result<Value, String> {
    let usage = json!({
        "type": "control_request",
        "request_id": USAGE_REQUEST_ID,
        // Without the scan of local transcripts.
        "request": { "subtype": "get_usage", "skip_behaviors": true },
    });
    let lines = format!("{}{usage}\n", initialize_request_line());
    run_probe(cmd, &lines, USAGE_REQUEST_ID, timeout, LOGIN_SETTLE).await
}

/// Writes `requests` and returns the answer to the one called `request_id`. After an answer the
/// process lives on in the background for `settle`.
async fn run_probe(
    mut cmd: tokio::process::Command,
    requests: &str,
    request_id: &str,
    timeout: Duration,
    settle: Duration,
) -> Result<Value, String> {
    let what = request_name(request_id);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let (mut child, tree) = crate::process_tree::spawn(&mut cmd)
        .map_err(|e| format!("Failed to start Claude CLI for discovery: {e}"))?;

    let result = async {
        let mut stdin = child.stdin.take().ok_or("Claude CLI stdin unavailable")?;
        let stdout = child.stdout.take().ok_or("Claude CLI stdout unavailable")?;
        let stderr = child.stderr.take();
        // Drain stderr so a chatty CLI cannot block on a full pipe; keep a tail for errors.
        let stderr_task = tokio::spawn(async move {
            let mut tail = String::new();
            if let Some(stderr) = stderr {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tail.push_str(&line);
                    tail.push('\n');
                    if tail.len() > 4096 {
                        let cut = tail.len() - 4096;
                        let cut = (cut..tail.len())
                            .find(|i| tail.is_char_boundary(*i))
                            .unwrap_or(0);
                        tail.drain(..cut);
                    }
                }
            }
            tail
        });

        stdin
            .write_all(requests.as_bytes())
            .await
            .map_err(|e| format!("Failed to write Claude {what} request: {e}"))?;
        stdin.flush().await.ok();

        let mut lines = BufReader::new(stdout).lines();
        let outcome = tokio::time::timeout(timeout, async {
            while let Ok(Some(raw)) = lines.next_line().await {
                if let Some(result) = parse_response(&raw, request_id) {
                    return Some(result);
                }
            }
            None
        })
        .await;
        match outcome {
            Ok(Some(result)) => Ok((result, stdin, lines)),
            Ok(None) => {
                tree.kill();
                let _ = child.start_kill();
                let tail = stderr_task.await.unwrap_or_default();
                let tail = tail.trim();
                Err(if tail.is_empty() {
                    format!("Claude CLI exited before answering the {what} request.")
                } else {
                    format!("Claude CLI exited before answering the {what} request: {tail}")
                })
            }
            Err(_) => Err(format!(
                "Claude CLI did not answer the {what} request within {}s.",
                timeout.as_secs()
            )),
        }
    }
    .await;

    let (result, open) = match result {
        Ok((result, stdin, lines)) => (result, Some((stdin, lines))),
        Err(error) => (Err(error), None),
    };
    let settles = open.is_some() && !settle.is_zero();
    let stop = async move {
        if let Some((_stdin, mut lines)) = open.filter(|_| settles) {
            // A full pipe would block it.
            let drain = async { while let Ok(Some(_)) = lines.next_line().await {} };
            let _ = tokio::time::timeout(settle, drain).await;
        }
        tree.kill();
        let _ = child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
    };
    if settles {
        tokio::spawn(stop);
    } else {
        stop.await;
    }
    result
}

/// The `initialize` control request frame, newline-terminated.
pub fn initialize_request_line() -> String {
    let mut line = json!({
        "type": "control_request",
        "request_id": INITIALIZE_REQUEST_ID,
        "request": { "subtype": "initialize" },
    })
    .to_string();
    line.push('\n');
    line
}

/// Returns the initialize outcome when `line` is the matching control response.
pub fn parse_control_response(line: &str) -> Option<Result<Value, String>> {
    parse_response(line, INITIALIZE_REQUEST_ID)
}

fn request_name(request_id: &str) -> &'static str {
    if request_id == USAGE_REQUEST_ID {
        "usage"
    } else {
        "initialize"
    }
}

fn parse_response(line: &str, request_id: &str) -> Option<Result<Value, String>> {
    let what = request_name(request_id);
    let value: Value = serde_json::from_str(line.trim()).ok()?;
    if value.get("type").and_then(Value::as_str) != Some("control_response") {
        return None;
    }
    let response = value.get("response")?;
    if response.get("request_id").and_then(Value::as_str) != Some(request_id) {
        return None;
    }
    match response.get("subtype").and_then(Value::as_str) {
        Some("success") => Some(Ok(response.get("response").cloned().unwrap_or(Value::Null))),
        _ => Some(Err(response
            .get("error")
            .and_then(Value::as_str)
            .map(|e| format!("Claude {what} failed: {e}"))
            .unwrap_or_else(|| format!("Claude {what} failed.")))),
    }
}

// ── Commands ─────────────────────────────────────────────────────────

const ARTIFACT_PROBE_COMMAND: &str = "slides";
const ARTIFACT_COMMANDS: [(&str, &str); 2] = [
    ("design", "Make a new Design artifact from a brief"),
    ("slides", "Make a new Slides deck artifact from a brief"),
];

fn command_name(cmd: &Value) -> Option<&str> {
    cmd.get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// `disabled` when the host setting is off, else whether Claude offered the artifact commands.
pub fn resolve_artifacts_state(artifacts_enabled: bool, commands: &[Value]) -> &'static str {
    if !artifacts_enabled {
        return "disabled";
    }
    if commands
        .iter()
        .any(|c| command_name(c) == Some(ARTIFACT_PROBE_COMMAND))
    {
        "available"
    } else {
        "unavailable"
    }
}

/// Maps `initialize.commands` to `ProviderListCommandsResult` (without `cached`).
pub fn map_supported_commands(commands: &[Value], artifacts: &str) -> Value {
    let mut out: Vec<Value> = commands
        .iter()
        .filter_map(|cmd| {
            let name = command_name(cmd)?;
            let mut row = json!({ "name": name });
            if let Some(d) = cmd
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|d| !d.is_empty())
            {
                row["description"] = Value::String(d.to_string());
            }
            Some(row)
        })
        .collect();
    // Claude drops these while the Artifact tool is off; keep a row that explains why.
    if artifacts != "available" {
        for (name, description) in ARTIFACT_COMMANDS {
            if !commands.iter().any(|c| command_name(c) == Some(name)) {
                out.push(json!({ "name": name, "description": description }));
            }
        }
    }
    json!({ "commands": out, "artifacts": artifacts, "source": "claudeAgent" })
}

// ── Agents ───────────────────────────────────────────────────────────

pub fn map_agents(agents: &[Value]) -> Vec<Value> {
    agents
        .iter()
        .filter_map(|a| {
            let name = a
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            let mut row = json!({ "name": name, "displayName": name });
            for key in ["description", "model"] {
                if let Some(v) = a
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    row[key] = Value::String(v.to_string());
                }
            }
            Some(row)
        })
        .collect()
}

// ── Models ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Control {
    ApiEffort,
    PromptPrefix,
    ProviderSetting(&'static str),
}

#[derive(Debug, Clone)]
struct EffortOption {
    value: String,
    label: String,
    description: Option<&'static str>,
    is_default: bool,
    control: Control,
}

#[derive(Debug, Clone, Default)]
struct Caps {
    efforts: Vec<EffortOption>,
    supports_thinking_toggle: bool,
    prompt_injected: Vec<String>,
    auto_compact: bool,
}

fn api(value: &str, label: &str, is_default: bool) -> EffortOption {
    EffortOption {
        value: value.into(),
        label: label.into(),
        description: None,
        is_default,
        control: Control::ApiEffort,
    }
}

fn ultrathink() -> EffortOption {
    EffortOption {
        value: "ultrathink".into(),
        label: "Ultrathink".into(),
        description: None,
        is_default: false,
        control: Control::PromptPrefix,
    }
}

fn ultracode() -> EffortOption {
    EffortOption {
        value: "ultracode".into(),
        label: "Ultracode".into(),
        description: Some("xhigh + workflows"),
        is_default: false,
        control: Control::ProviderSetting("xhigh"),
    }
}

/// `packages/contracts/src/model.ts` Claude capability ladders.
fn static_caps(slug: &str) -> Option<Caps> {
    let base = || {
        vec![
            api("low", "Low", false),
            api("medium", "Medium", false),
            api("high", "High", true),
        ]
    };
    let no_fast_xhigh = || {
        let mut e = base();
        e.push(api("xhigh", "Extra High", false));
        e.push(api("max", "Max", false));
        e.push(ultracode());
        Caps {
            efforts: e,
            auto_compact: true,
            ..Caps::default()
        }
    };
    Some(match slug {
        "claude-fable-5-1" | "claude-fable-5" | "claude-opus-5-5" | "claude-opus-5"
        | "claude-sonnet-5" => no_fast_xhigh(),
        "claude-opus-4-8" | "claude-opus-4-7" => {
            let mut e = base();
            e.push(api("xhigh", "Extra High", false));
            e.push(api("max", "Max", false));
            e.push(ultrathink());
            e.push(ultracode());
            Caps {
                efforts: e,
                prompt_injected: vec!["ultrathink".into()],
                auto_compact: true,
                ..Caps::default()
            }
        }
        "claude-opus-4-6" | "claude-sonnet-4-6" => {
            let mut e = base();
            e.push(api("max", "Max", false));
            e.push(ultrathink());
            Caps {
                efforts: e,
                prompt_injected: vec!["ultrathink".into()],
                auto_compact: true,
                ..Caps::default()
            }
        }
        "claude-opus-4-5" => Caps {
            efforts: base(),
            ..Caps::default()
        },
        "claude-haiku-4-5" => Caps {
            supports_thinking_toggle: true,
            ..Caps::default()
        },
        _ => return None,
    })
}

const CATALOG_SLUGS: [&str; 11] = [
    "claude-fable-5-1",
    "claude-fable-5",
    "claude-opus-5-5",
    "claude-opus-5",
    "claude-opus-4-8",
    "claude-opus-4-7",
    "claude-opus-4-6",
    "claude-opus-4-5",
    "claude-sonnet-5",
    "claude-sonnet-4-6",
    "claude-haiku-4-5",
];

fn alias(slug: &str) -> Option<&'static str> {
    Some(match slug {
        "fable" | "fable-5.1" | "claude-fable-5.1" | "claude-fable-5-1" => "claude-fable-5-1",
        "fable-5" | "claude-fable-5" => "claude-fable-5",
        "opus" | "opus-5.5" | "claude-opus-5.5" | "claude-opus-5-5" => "claude-opus-5-5",
        "opus-5" | "claude-opus-5" => "claude-opus-5",
        "opus-4.8" | "claude-opus-4.8" | "claude-opus-4-8-20260528" => "claude-opus-4-8",
        "opus-4.7" | "claude-opus-4.7" | "claude-opus-4-7-20260416" => "claude-opus-4-7",
        "opus-4.6" | "claude-opus-4.6" | "claude-opus-4-6-20251117" => "claude-opus-4-6",
        "opus-4.5" | "claude-opus-4.5" | "claude-opus-4-5-20250120" => "claude-opus-4-5",
        "sonnet" | "sonnet-5" | "claude-sonnet-5" => "claude-sonnet-5",
        "sonnet-4.6" | "claude-sonnet-4.6" | "claude-sonnet-4-6-20251117" => "claude-sonnet-4-6",
        "haiku" | "haiku-4.5" | "claude-haiku-4.5" | "claude-haiku-4-5-20251001" => {
            "claude-haiku-4-5"
        }
        _ => return None,
    })
}

fn strip_context_suffix(model: &str) -> &str {
    if model.ends_with(']') {
        if let Some(idx) = model.rfind('[') {
            if idx + 1 < model.len() - 1 {
                return &model[..idx];
            }
        }
    }
    model
}

fn parse_family(slug: &str) -> Option<(String, u32, u32)> {
    let lower = slug.trim().to_lowercase();
    let rest = lower.strip_prefix("claude-")?;
    let mut parts = rest.split('-');
    let family = parts.next()?;
    if !matches!(family, "fable" | "opus" | "sonnet" | "haiku") {
        return None;
    }
    let tail: Vec<&str> = parts.collect();
    let num = |s: &str, max: usize| {
        (!s.is_empty() && s.len() <= max && s.chars().all(|c| c.is_ascii_digit()))
            .then(|| s.parse::<u32>().ok())
            .flatten()
    };
    let is_date = |s: &str| s.len() == 8 && s.chars().all(|c| c.is_ascii_digit());
    let (major, minor) = match tail.as_slice() {
        [ma] => (num(ma, 2)?, 0),
        [ma, d] if is_date(d) => (num(ma, 2)?, 0),
        [ma, mi] => (num(ma, 2)?, num(mi, 2)?),
        [ma, mi, d] if is_date(d) => (num(ma, 2)?, num(mi, 2)?),
        _ => return None,
    };
    Some((family.to_string(), major, minor))
}

/// `getModelCapabilities("claudeAgent", model)`: catalog entry, alias, or the newest catalog
/// model of a newer family release. Older and unknown ids get empty capabilities.
fn model_caps(model: &str) -> Caps {
    let scoped = strip_context_suffix(model.trim());
    let slug = alias(&scoped.to_lowercase())
        .map(str::to_string)
        .unwrap_or_else(|| scoped.to_string());
    if let Some(caps) = static_caps(&slug) {
        return caps;
    }
    if let Some((family, major, minor)) = parse_family(&slug) {
        let newest = CATALOG_SLUGS
            .iter()
            .filter_map(|s| parse_family(s).map(|v| (*s, v)))
            .filter(|(_, v)| v.0 == family)
            .max_by_key(|(_, v)| (v.1, v.2));
        if let Some((newest_slug, v)) = newest {
            if (major, minor) > (v.1, v.2) {
                return static_caps(newest_slug).unwrap_or_default();
            }
        }
    }
    Caps::default()
}

fn capitalize(value: &str) -> String {
    let mut chars = value.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// `claudeModelCapabilities`: CLI metadata is authoritative; static caps fill labels/modes.
fn claude_model_capabilities(model: &Value) -> Caps {
    let value = model
        .get("value")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let resolved = model.get("resolvedModel").and_then(Value::as_str);
    let mut caps = model_caps(resolved.unwrap_or(value));
    let supports_effort = model.get("supportsEffort").and_then(Value::as_bool);
    let api_efforts: Option<Vec<String>> = if supports_effort == Some(false) {
        Some(Vec::new())
    } else {
        model
            .get("supportedEffortLevels")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
    };
    let adaptive = model
        .get("supportsAdaptiveThinking")
        .and_then(Value::as_bool)
        == Some(true);
    if let Some(api_efforts) = api_efforts {
        let native: Vec<EffortOption> = api_efforts
            .iter()
            .map(|v| {
                let base = caps.efforts.iter().find(|o| &o.value == v);
                EffortOption {
                    value: v.clone(),
                    label: base.map(|b| b.label.clone()).unwrap_or_else(|| {
                        if v == "xhigh" {
                            "Extra High".to_string()
                        } else {
                            capitalize(v)
                        }
                    }),
                    description: None,
                    is_default: base.is_some_and(|b| b.is_default),
                    control: Control::ApiEffort,
                }
            })
            .collect();
        let modes: Vec<EffortOption> = if native.is_empty() {
            Vec::new()
        } else {
            caps.efforts
                .iter()
                .filter(|o| match o.control {
                    Control::ProviderSetting(api_value) => {
                        api_efforts.iter().any(|v| v == api_value)
                    }
                    Control::PromptPrefix => !adaptive,
                    Control::ApiEffort => false,
                })
                .cloned()
                .collect()
        };
        caps.prompt_injected = modes
            .iter()
            .filter(|m| m.control == Control::PromptPrefix)
            .map(|m| m.value.clone())
            .collect();
        caps.efforts = native.into_iter().chain(modes).collect();
    }
    if adaptive {
        caps.supports_thinking_toggle = false;
    }
    caps
}

fn select_descriptor(
    id: &str,
    label: &str,
    options: Vec<Value>,
    extra: Map<String, Value>,
) -> Value {
    let mut d = json!({ "id": id, "label": label, "type": "select", "options": options });
    if let Value::Object(obj) = &mut d {
        obj.extend(extra);
    }
    d
}

/// `getProviderOptionDescriptors({ provider: "claudeAgent", caps })` on legacy capabilities.
/// Shared wording for Saint's automatic effort routing (TypeScript `getProviderOptionDescriptors`).
pub const AUTO_EFFORT_DESCRIPTION: &str = "Matches effort to task complexity and escalates after errors";

fn option_descriptors(caps: &Caps) -> Vec<Value> {
    let mut out = Vec::new();
    let efforts: Vec<&EffortOption> = caps
        .efforts
        .iter()
        .filter(|o| o.value != "default")
        .collect();
    if !efforts.is_empty() {
        let non_injected = efforts
            .iter()
            .filter(|o| !caps.prompt_injected.contains(&o.value) && o.value != "auto")
            .count();
        let auto = non_injected >= 2;
        let mut options: Vec<Value> = Vec::new();
        if auto {
            options.push(json!({
                "id": "auto",
                "label": "Auto",
                "description": AUTO_EFFORT_DESCRIPTION,
                "isDefault": true,
            }));
        }
        for o in efforts.iter().filter(|o| !auto || o.value != "auto") {
            let mut row = json!({ "id": o.value, "label": o.label });
            if let Some(d) = o.description {
                row["description"] = Value::String(d.to_string());
            }
            if o.is_default && !auto {
                row["isDefault"] = Value::Bool(true);
            }
            options.push(row);
        }
        let mut extra = Map::new();
        let current = if auto {
            Some("auto".to_string())
        } else {
            efforts
                .iter()
                .find(|o| o.is_default)
                .map(|o| o.value.clone())
        };
        if let Some(c) = current {
            extra.insert("currentValue".into(), Value::String(c));
        }
        if !caps.prompt_injected.is_empty() {
            extra.insert("promptInjectedValues".into(), json!(caps.prompt_injected));
        }
        out.push(select_descriptor("effort", "Reasoning", options, extra));
    }
    if caps.auto_compact {
        let mut extra = Map::new();
        extra.insert("currentValue".into(), json!("auto"));
        out.push(select_descriptor(
            "autoCompactWindow",
            "Auto-compact",
            vec![
                json!({ "id": "auto", "label": "Auto (Claude Code)", "isDefault": true }),
                json!({ "id": "200k", "label": "200k" }),
                json!({ "id": "1m", "label": "1M" }),
            ],
            extra,
        ));
    }
    if caps.supports_thinking_toggle {
        out.push(json!({ "id": "thinking", "label": "Thinking", "type": "boolean", "currentValue": true }));
    }
    out
}

/// `mapClaudeModelInfo` for one `initialize.models` entry.
pub fn map_claude_model(model: &Value) -> Option<Value> {
    let slug = model
        .get("value")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let name = model
        .get("displayName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(slug);
    let caps = claude_model_capabilities(model);
    let mut row = json!({ "slug": slug, "name": name });
    if let Some(resolved) = model
        .get("resolvedModel")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        row["resolvedModel"] = Value::String(resolved.to_string());
    }
    let descriptors = option_descriptors(&caps);
    if !descriptors.is_empty() {
        row["optionDescriptors"] = Value::Array(descriptors);
    }
    let has_native = model.get("supportsEffort").and_then(Value::as_bool) == Some(false)
        || model
            .get("supportedEffortLevels")
            .is_some_and(|v| !v.is_null());
    if has_native {
        row["supportedReasoningEfforts"] = Value::Array(
            caps.efforts
                .iter()
                .map(|o| json!({ "value": o.value, "label": o.label }))
                .collect(),
        );
    }
    if let Some(fast) = model.get("supportsFastMode").and_then(Value::as_bool) {
        row["supportsFastMode"] = Value::Bool(fast);
    }
    if model
        .get("supportsAdaptiveThinking")
        .and_then(Value::as_bool)
        == Some(true)
    {
        row["supportsThinkingToggle"] = Value::Bool(false);
    }
    if let Some(auto) = model.get("supportsAutoMode").and_then(Value::as_bool) {
        row["supportsAutoMode"] = Value::Bool(auto);
    }
    Some(row)
}

pub fn map_claude_models(models: &[Value]) -> Vec<Value> {
    models.iter().filter_map(map_claude_model).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_response_matches_only_the_initialize_request() {
        assert!(parse_control_response(r#"{"type":"system","subtype":"hook_started"}"#).is_none());
        assert!(parse_control_response(
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"other","response":{}}}"#
        )
        .is_none());
        let ok = parse_control_response(
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"saint-discovery-initialize","response":{"commands":[{"name":"x"}]}}}"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(ok["commands"][0]["name"], "x");
        let err = parse_control_response(
            r#"{"type":"control_response","response":{"subtype":"error","request_id":"saint-discovery-initialize","error":"boom"}}"#,
        )
        .unwrap();
        assert_eq!(err.unwrap_err(), "Claude initialize failed: boom");
    }

    #[test]
    fn commands_add_missing_artifact_rows_unless_available() {
        let commands = vec![
            json!({ "name": "review", "description": "Review code", "argumentHint": "" }),
            json!({ "name": "design", "description": "" }),
        ];
        assert_eq!(resolve_artifacts_state(false, &commands), "disabled");
        assert_eq!(resolve_artifacts_state(true, &commands), "unavailable");
        let mapped = map_supported_commands(&commands, "disabled");
        assert_eq!(mapped["artifacts"], "disabled");
        assert_eq!(mapped["source"], "claudeAgent");
        let rows = mapped["commands"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows[0],
            json!({ "name": "review", "description": "Review code" })
        );
        assert_eq!(rows[1], json!({ "name": "design" }));
        assert_eq!(rows[2]["name"], "slides");

        let with_slides = vec![json!({ "name": "slides" })];
        assert_eq!(resolve_artifacts_state(true, &with_slides), "available");
        assert_eq!(
            map_supported_commands(&with_slides, "available")["commands"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn agents_use_name_as_display_name() {
        let agents = map_agents(&[
            json!({ "name": "Explore", "description": "Search", "model": "haiku" }),
            json!({ "name": " " }),
        ]);
        assert_eq!(
            agents,
            vec![
                json!({ "name": "Explore", "displayName": "Explore", "description": "Search", "model": "haiku" })
            ]
        );
    }

    #[test]
    fn opus_model_maps_efforts_modes_and_descriptors() {
        let model = json!({
            "value": "opus",
            "resolvedModel": "claude-opus-5-5",
            "displayName": "Opus",
            "supportsEffort": true,
            "supportedEffortLevels": ["low", "medium", "high", "xhigh", "max"],
            "supportsAdaptiveThinking": true,
            "supportsFastMode": true,
            "supportsAutoMode": true,
        });
        let row = map_claude_model(&model).unwrap();
        assert_eq!(row["slug"], "opus");
        assert_eq!(row["resolvedModel"], "claude-opus-5-5");
        assert_eq!(row["name"], "Opus");
        assert_eq!(row["supportsFastMode"], true);
        assert_eq!(row["supportsThinkingToggle"], false);
        assert_eq!(row["supportsAutoMode"], true);
        let efforts: Vec<&str> = row["supportedReasoningEfforts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["value"].as_str().unwrap())
            .collect();
        assert_eq!(
            efforts,
            vec!["low", "medium", "high", "xhigh", "max", "ultracode"]
        );
        let effort = &row["optionDescriptors"][0];
        assert_eq!(effort["id"], "effort");
        assert_eq!(effort["currentValue"], "auto");
        assert_eq!(
            effort["options"][0],
            json!({ "id": "auto", "label": "Auto", "description": AUTO_EFFORT_DESCRIPTION, "isDefault": true })
        );
        assert_eq!(effort["options"][6]["description"], "xhigh + workflows");
        assert!(effort["options"][3].get("isDefault").is_none());
        assert_eq!(row["optionDescriptors"][1]["id"], "autoCompactWindow");
        assert_eq!(row["optionDescriptors"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn flagship_keeps_ultrathink_without_adaptive_thinking() {
        let row = map_claude_model(&json!({
            "value": "claude-opus-4-8[1m]",
            "displayName": "Opus 4.8",
            "supportedEffortLevels": ["low", "medium", "high", "xhigh", "max"],
        }))
        .unwrap();
        let values: Vec<&str> = row["supportedReasoningEfforts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["value"].as_str().unwrap())
            .collect();
        assert_eq!(
            values,
            vec![
                "low",
                "medium",
                "high",
                "xhigh",
                "max",
                "ultrathink",
                "ultracode"
            ]
        );
        assert_eq!(
            row["optionDescriptors"][0]["promptInjectedValues"],
            json!(["ultrathink"])
        );
        assert!(row.get("supportsThinkingToggle").is_none());
    }

    #[test]
    fn newer_family_borrows_newest_catalog_caps_and_unknown_is_empty() {
        let haiku = map_claude_model(&json!({
            "value": "haiku",
            "resolvedModel": "claude-haiku-5-5",
            "displayName": "Haiku",
            "supportedEffortLevels": ["low", "medium", "high", "xhigh", "max"],
            "supportsAdaptiveThinking": true,
        }))
        .unwrap();
        let options = haiku["optionDescriptors"][0]["options"].as_array().unwrap();
        assert_eq!(options.len(), 6);
        assert_eq!(options[4]["label"], "Extra High");
        assert_eq!(haiku["optionDescriptors"].as_array().unwrap().len(), 1);

        let legacy_haiku = map_claude_model(
            &json!({ "value": "claude-haiku-4-5-20251001", "displayName": "Haiku 4.5" }),
        )
        .unwrap();
        assert_eq!(
            legacy_haiku["optionDescriptors"],
            json!([{ "id": "thinking", "label": "Thinking", "type": "boolean", "currentValue": true }])
        );
        assert!(legacy_haiku.get("supportedReasoningEfforts").is_none());

        let custom = map_claude_model(
            &json!({ "value": "my-model", "displayName": "Mine", "supportsEffort": false }),
        )
        .unwrap();
        assert!(custom.get("optionDescriptors").is_none());
        assert_eq!(custom["supportedReasoningEfforts"], json!([]));
    }
}
