//! What a live Claude process says about its context and MCP servers (TypeScript
//! `ClaudeAdapter.getContextUsage` and `getMcpStatus`). The process answers during a turn and
//! while it waits for the next one; a thread without a process has no live view.
use super::{claude_context_categories, rounded, turn_tasks::TaskCommand};
use crate::AppState;
use serde_json::{json, Map, Value};
use std::time::Duration;

/// TypeScript `CLAUDE_CONTEXT_USAGE_TIMEOUT_MS`.
const CONTEXT_LIMIT: Duration = Duration::from_secs(1);
/// TypeScript `CLAUDE_MCP_STATUS_TIMEOUT_MS`.
const MCP_LIMIT: Duration = Duration::from_secs(2);

async fn ask(state: &AppState, thread: &str, request: Value, limit: Duration) -> Option<Value> {
    let command = TaskCommand::Ask(request.clone());
    let answer = match state.turn_runtime.control_task(thread, command).await {
        Some(answer) => answer,
        None => state.claude_processes.ask(thread, request)?,
    };
    tokio::time::timeout(limit, answer).await.ok()?.ok()?.ok()
}

pub(crate) async fn context_usage(state: &AppState, thread: &str) -> Option<Value> {
    let request = json!({ "subtype": "get_context_usage", "detail": "full" });
    let usage = ask(state, thread, request, CONTEXT_LIMIT).await?;
    usage.is_object().then(|| format_context_usage(&usage))
}

pub(crate) async fn mcp_status(state: &AppState, thread: &str) -> Option<Value> {
    let answer = ask(state, thread, json!({ "subtype": "mcp_status" }), MCP_LIMIT).await?;
    let servers = answer["mcpServers"].as_array()?;
    let servers: Vec<Value> = servers.iter().filter_map(format_mcp_server).collect();
    Some(json!({ "supported": true, "live": true, "servers": servers }))
}

fn text(value: &Value) -> Option<&str> {
    let text = value.as_str().map(str::trim);
    text.filter(|text| !text.is_empty())
}

/// TypeScript `formatClaudeMcpStatusResult`.
fn format_mcp_server(server: &Value) -> Option<Value> {
    // A state Saint does not know is still a server Claude knows about.
    const KNOWN: [&str; 5] = ["connected", "needs-auth", "failed", "pending", "disabled"];
    let status = server["status"].as_str();
    let status = status.filter(|status| KNOWN.contains(status));
    let status = status.unwrap_or("configured");
    let mut out = json!({ "name": text(&server["name"])?, "status": status });
    if let Some(tools) = server["tools"].as_array() {
        out["toolCount"] = tools.len().into();
    }
    let config = &server["config"];
    let transport = text(&config["type"]).or(config["command"].as_str().map(|_| "stdio"));
    for (key, value) in [
        ("scope", text(&server["scope"])),
        ("transport", transport),
        ("error", text(&server["error"])),
    ] {
        if let Some(value) = value {
            out[key] = value.into();
        }
    }
    Some(out)
}

/// The rows of `list`, with these fields and the token counts called `tokens`.
fn rows(list: &Value, fields: &[&str], tokens: &[&str]) -> Vec<Value> {
    let row = |entry: &Value| {
        let mut row = Map::new();
        for field in fields {
            row.insert((*field).into(), entry[field].as_str()?.into());
        }
        for field in tokens {
            row.insert((*field).into(), rounded(&entry[field]).into());
        }
        if let Some(loaded) = entry["isLoaded"].as_bool() {
            row.insert("isLoaded".into(), loaded.into());
        }
        Some(Value::Object(row))
    };
    let list = list.as_array().into_iter().flatten();
    list.filter_map(row).collect()
}

/// TypeScript `formatClaudeContextUsageResult`.
fn format_context_usage(usage: &Value) -> Value {
    let positive = |key: &str| usage[key].as_f64().filter(|value| *value > 0.0);
    let total = rounded(&usage["totalTokens"]);
    let raw = positive("rawMaxTokens");
    let threshold = positive("autoCompactThreshold");
    let max = threshold.or_else(|| positive("maxTokens")).or(raw);
    let percentage = match (usage["percentage"].as_f64(), max) {
        (Some(percentage), _) => Some(percentage.clamp(0.0, 100.0)),
        (None, Some(max)) => Some((total as f64 / max * 100.0).min(100.0)),
        _ => None,
    };
    let mut deferred = rows(&usage["deferredBuiltinTools"], &["name"], &["tokens"]);
    for tool in &mut deferred {
        tool["isLoaded"] = (tool["isLoaded"] == true).into();
    }
    let mut out = json!({
        "supported": true,
        "live": true,
        "provider": "claudeAgent",
        "totalTokens": total,
        "isAutoCompactEnabled": usage["isAutoCompactEnabled"] == true,
        "categories": claude_context_categories(usage),
        "mcpTools": rows(&usage["mcpTools"], &["name", "serverName"], &["tokens"]),
        "deferredBuiltinTools": deferred,
        "systemTools": rows(&usage["systemTools"], &["name"], &["tokens"]),
        "systemPromptSections": rows(&usage["systemPromptSections"], &["name"], &["tokens"]),
        "memoryFiles": rows(&usage["memoryFiles"], &["path", "type"], &["tokens"]),
        "agents": rows(&usage["agents"], &["agentType", "source"], &["tokens"]),
    });
    if let Some(model) = usage["model"]
        .as_str()
        .filter(|model| !model.trim().is_empty())
    {
        out["model"] = model.into();
    }
    for (key, limit) in [
        ("maxTokens", max),
        ("rawMaxTokens", raw),
        ("autoCompactThreshold", threshold),
    ] {
        if let Some(limit) = limit {
            out[key] = json!(limit.round() as u64);
        }
    }
    if let Some(percentage) = percentage {
        out["percentage"] = json!(percentage);
    }
    let skills = &usage["skills"];
    if skills.is_object() {
        out["skills"] = json!({
            "totalSkills": rounded(&skills["totalSkills"]),
            "includedSkills": rounded(&skills["includedSkills"]),
            "tokens": rounded(&skills["tokens"]),
            "skillFrontmatter": rows(&skills["skillFrontmatter"], &["name", "source"], &["tokens"]),
        });
    }
    let messages = &usage["messageBreakdown"];
    if messages.is_object() {
        let mut breakdown = Map::new();
        for key in [
            "toolCallTokens",
            "toolResultTokens",
            "attachmentTokens",
            "assistantMessageTokens",
            "userMessageTokens",
            "redirectedContextTokens",
            "unattributedTokens",
        ] {
            breakdown.insert(key.into(), rounded(&messages[key]).into());
        }
        let calls = rows(
            &messages["toolCallsByType"],
            &["name"],
            &["callTokens", "resultTokens"],
        );
        breakdown.insert("toolCallsByType".into(), calls.into());
        let attached = rows(&messages["attachmentsByType"], &["name"], &["tokens"]);
        breakdown.insert("attachmentsByType".into(), attached.into());
        out["messageBreakdown"] = breakdown.into();
    }
    out
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::claude_live::tests::{fixture, THREAD};
    use super::*;

    #[tokio::test]
    async fn a_live_process_shows_its_context_and_servers_between_and_during_turns() {
        let f = fixture();
        assert!(context_usage(&f.state, THREAD).await.is_none());
        f.run("one", json!({})).await;
        f.wait("idle", |f| f.state.claude_processes.is_idle(THREAD))
            .await;
        for running in [false, true] {
            if running {
                f.send("slow", json!({})).await;
                f.wait("the turn", |f| f.log("prompt").len() == 2).await;
            }
            let usage = context_usage(&f.state, THREAD).await.unwrap();
            assert_eq!(
                (&usage["live"], &usage["totalTokens"]),
                (&json!(true), &json!(45))
            );
            let servers = mcp_status(&f.state, THREAD).await.unwrap();
            assert_eq!(
                servers["servers"],
                json!([{ "name": "docs", "status": "connected", "toolCount": 2, "transport": "stdio" }])
            );
        }
        // Asking never replaced the process or ended the turn.
        assert_eq!(f.log("launch").len(), 1);
        assert_eq!(f.turns_completed(), 1);
    }

    #[test]
    fn context_details_follow_the_contract() {
        let usage = json!({
            "model": "m", "totalTokens": 50.4, "maxTokens": 200, "rawMaxTokens": 200, "autoCompactThreshold": 100,
            "isAutoCompactEnabled": true, "categories": [{ "name": "Messages", "tokens": 9.6, "kind": "used" }],
            "mcpTools": [{ "name": "t", "serverName": "s", "tokens": 3, "isLoaded": false }, { "name": "broken" }],
            "deferredBuiltinTools": [{ "name": "d", "tokens": 1 }],
            "messageBreakdown": { "toolCallTokens": 4, "toolCallsByType": [{ "name": "Read", "callTokens": 1, "resultTokens": 2 }] },
        });
        let shown = format_context_usage(&usage);
        assert_eq!(
            (&shown["totalTokens"], &shown["maxTokens"]),
            (&json!(50), &json!(100))
        );
        assert_eq!(shown["percentage"], 50.0);
        assert_eq!(
            shown["mcpTools"],
            json!([{ "name": "t", "serverName": "s", "tokens": 3, "isLoaded": false }])
        );
        assert_eq!(
            shown["deferredBuiltinTools"],
            json!([{ "name": "d", "tokens": 1, "isLoaded": false }])
        );
        assert_eq!(
            shown["messageBreakdown"]["toolCallsByType"][0]["resultTokens"],
            2
        );
        assert!(shown.get("skills").is_none());
    }
}
