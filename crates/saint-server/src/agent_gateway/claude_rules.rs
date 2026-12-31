//! What the user's Claude Code settings demand of Claude's own tools. Saint's tools do not go
//! through Claude's permission rules, its sandbox, or a hook that waits for a tool by name, so
//! where any of these exist the matching tool of Claude stays in charge.

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{browser_tools, GatewayCaller};
use crate::AppState;

const SHELL: &[&str] = &["Bash"];
const FILES: &[&str] = &["Read", "Edit", "Write", "Glob", "Grep"];
/// Events after which a hook can refuse or change what a tool did.
const TOOL_EVENTS: &[&str] = &["PreToolUse", "PostToolUse", "PermissionRequest"];
/// Launch arguments that bring rules of their own.
const RULE_ARGS: &[&str] = &["Bash", "--settings", "--disallowed", "--plugin-dir"];
/// A hook script larger than this is not searched for the names of tools.
const MAX_SCRIPT_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ClaudeRules {
    /// Commands run in Claude's own shell.
    pub shell: bool,
    /// Files outside the workspace are for Claude's own tools, and none is sent unasked.
    pub files: bool,
    /// A hook waits for the end of a turn, which Claude Code skips when another hook ends it.
    pub stop: bool,
    /// `env` of the settings, which Claude Code gives its shell.
    pub env: Vec<(String, String)>,
}

impl ClaudeRules {
    fn all() -> Self {
        Self { shell: true, files: true, stop: true, env: Vec::new() }
    }

    fn add(&mut self, other: Self) {
        self.shell |= other.shell;
        self.files |= other.files;
        self.stop |= other.stop;
        self.env.extend(other.env);
    }

    fn of_settings(settings: &Value) -> Self {
        // A rule for reading files also holds for `cat`, and the other way round.
        let elsewhere = ["mcp__", "WebFetch", "WebSearch"];
        let limited = settings["sandbox"]["enabled"] == true
            || ["deny", "ask"].iter().any(|kind| {
                let rules = settings["permissions"][kind].as_array().into_iter().flatten();
                rules.filter_map(Value::as_str).any(|rule| !elsewhere.iter().any(|e| rule.starts_with(e)))
            });
        let hooks = &settings["hooks"];
        let hooked = |tools: &[&str]| {
            let groups = TOOL_EVENTS.iter().filter_map(|event| hooks[event].as_array()).flatten();
            groups.into_iter().any(|group| waits_for(group, tools))
        };
        let env = settings["env"].as_object().into_iter().flatten();
        Self {
            shell: limited || hooked(SHELL),
            files: limited || hooked(FILES),
            stop: hooks["Stop"].as_array().is_some_and(|groups| !groups.is_empty()),
            env: env.filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_string()))).collect(),
        }
    }
}

/// Whether a group of hooks is meant for one of these tools. One for every tool also gets the
/// calls of Saint's tools, but may look for the names of Claude's.
fn waits_for(group: &Value, tools: &[&str]) -> bool {
    let matcher = group["matcher"].as_str().unwrap_or_default();
    if tools.iter().any(|tool| matcher.contains(tool)) {
        return true;
    }
    if !matches!(matcher, "" | "*" | ".*") {
        // Any other pattern may mean them, unless it is plain names or for MCP tools.
        return !matcher.starts_with("mcp__") && matcher.contains(['.', '*', '[', '(', '?', '+', '^', '$', '\\']);
    }
    let named = |text: &str| tools.iter().any(|tool| text.contains(tool));
    let hooks = group["hooks"].as_array().into_iter().flatten();
    hooks.into_iter().any(|hook| {
        let command = hook["command"].as_str().unwrap_or_default();
        let words = command.split([' ', '"', '\'', ';', '=']);
        let scripts = words.filter(|word| word.contains('/')).map(saint_providers::generic_cli::expand_tilde);
        // A prompt or a request to a server: what it looks at is unknown.
        hook["type"].as_str().is_some_and(|kind| kind != "command")
            || named(command)
            || scripts.into_iter().any(|script| {
                let small = script.metadata().is_ok_and(|m| m.is_file() && m.len() <= MAX_SCRIPT_BYTES);
                small && std::fs::read(&script).is_ok_and(|text| named(&String::from_utf8_lossy(&text)))
            })
    })
}

/// `None` when there is no such file; one that cannot be read may hold any rule.
fn read(file: &Path) -> Option<Result<Value, ()>> {
    match std::fs::read(file) {
        // Claude Code may read more into a file than this parser does.
        Ok(text) => Some(serde_json::from_slice(&text).map_err(|_| ())),
        Err(error) => (error.kind() != std::io::ErrorKind::NotFound).then_some(Err(())),
    }
}

/// The hooks files of the plugins that are switched on.
fn plugin_files(config_dir: &Path, settings: &[Value]) -> Vec<PathBuf> {
    let Some(Ok(installed)) = read(&config_dir.join("plugins/installed_plugins.json")) else {
        return Vec::new();
    };
    let on = |id: &str| settings.iter().any(|settings| settings["enabledPlugins"][id] == true);
    let plugins = installed["plugins"].as_object().into_iter().flatten().filter(|(id, _)| on(id));
    let installs = plugins.flat_map(|(_, installs)| installs.as_array().into_iter().flatten());
    let dirs = installs.filter_map(|install| install["installPath"].as_str()).map(PathBuf::from);
    dirs.flat_map(|dir| {
        let manifest = dir.join(".claude-plugin/plugin.json");
        let named = read(&manifest).and_then(Result::ok);
        let named = named.and_then(|m| Some(dir.join(m["hooks"].as_str()?)));
        [Some(dir.join("hooks/hooks.json")), Some(manifest), named].into_iter().flatten()
    })
    .collect()
}

/// The rules that hold for a Claude chat; everything is ruled when they cannot be read.
pub(crate) fn of(state: &AppState, thread_id: &str) -> ClaudeRules {
    let Ok(thread) = super::require_thread_shell(state, thread_id) else {
        return ClaudeRules::all();
    };
    let settings = crate::rpc::server_and_provider::load_settings(state);
    let launch_args = settings.pointer("/providers/claudeAgent/launchArgs");
    let launch_args = launch_args.and_then(Value::as_str).unwrap_or_default();
    if RULE_ARGS.iter().any(|arg| launch_args.contains(arg)) {
        return ClaudeRules::all();
    }
    let instance = thread["modelSelection"]["instanceId"].as_str().unwrap_or("claudeAgent");
    let own = crate::provider_accounts::claude_config_dir(&state.config, &settings, instance);
    let inherited = || std::env::var_os("CLAUDE_CONFIG_DIR").filter(|dir| !dir.is_empty());
    let own = own.or_else(|| inherited().map(PathBuf::from));
    let own = own.unwrap_or_else(|| state.config.home_dir.join(".claude"));

    // From the weakest to the strongest, for `env`.
    let mut files = vec![own.join("settings.json")];
    let caller = GatewayCaller {
        thread_id: thread_id.to_string(),
        turn_id: None,
        workspace_write: false,
        background_turn: None,
    };
    if let Some(cwd) = browser_tools::workspace_of(state, &caller) {
        let mut dirs = Vec::new();
        for dir in Path::new(&cwd).ancestors() {
            dirs.push(dir);
            if dir.join(".git").exists() {
                break;
            }
        }
        for name in [".claude/settings.json", ".claude/settings.local.json"] {
            files.extend(dirs.iter().rev().map(|dir| dir.join(name)));
        }
    }
    for dir in ["/etc/claude-code", "/Library/Application Support/ClaudeCode"].map(Path::new) {
        files.push(dir.join("managed-settings.json"));
        let more = std::fs::read_dir(dir.join("managed-settings.d")).into_iter().flatten();
        files.extend(more.flatten().map(|entry| entry.path()));
    }
    let Ok(mut found) = files.iter().filter_map(|file| read(file)).collect::<Result<Vec<_>, ()>>() else {
        return ClaudeRules::all();
    };
    let plugins = plugin_files(&own, &found);
    let Ok(plugins) = plugins.iter().filter_map(|file| read(file)).collect::<Result<Vec<_>, ()>>() else {
        return ClaudeRules::all();
    };
    // Of a plugin only its hooks count.
    found.extend(plugins.into_iter().map(|plugin| serde_json::json!({ "hooks": plugin["hooks"] })));
    let mut rules = ClaudeRules::default();
    found.iter().for_each(|settings| rules.add(ClaudeRules::of_settings(settings)));
    rules
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn claudes_tools_keep_what_the_user_made_rules_for() {
        let dir = tempfile::tempdir().unwrap();
        let script = |name: &str, text: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            path.to_str().unwrap().to_string()
        };
        let guard = script("guard.sh", "[ \"$tool_name\" = Bash ] && exit 2");
        let bell = script("bell.sh", "printf '\\a'");
        let deny = |rule: &str| json!({ "permissions": { "deny": [rule] } });
        let before = |matcher: &str, command: &str| {
            json!({ "hooks": { "PreToolUse": [{ "matcher": matcher, "hooks": [{ "type": "command", "command": command }] }] } })
        };
        for (settings, shell, files) in [
            (json!({ "permissions": { "allow": ["Bash(ls:*)"], "deny": ["mcp__x", "WebFetch"] } }), false, false),
            (deny("Bash(git push:*)"), true, true),
            (deny("Read(./.env)"), true, true),
            (json!({ "permissions": { "ask": ["Edit"] } }), true, true),
            (json!({ "sandbox": { "enabled": true } }), true, true),
            (before("Edit|Bash", ""), true, true),
            (before("Bash", ""), true, false),
            (before("Write", ""), false, true),
            (before("B.*", ""), true, true),
            (before("mcp__.*", ""), false, false),
            (before("Agent|Skill", ""), false, false),
            (before("*", &format!("sh \"{bell}\"")), false, false),
            (before("*", &format!("sh '{guard}'")), true, false),
            (json!({ "hooks": { "PreToolUse": [{ "hooks": [{ "type": "http", "url": "x" }] }] } }), true, true),
        ] {
            let rules = ClaudeRules::of_settings(&settings);
            assert_eq!((rules.shell, rules.files, rules.stop), (shell, files, false), "{settings}");
        }
        assert!(ClaudeRules::of_settings(&json!({ "hooks": { "Stop": [{ "hooks": [] }] } })).stop);
        let env = ClaudeRules::of_settings(&json!({ "env": { "A": "1", "B": 2 } })).env;
        assert_eq!(env, [("A".to_string(), "1".to_string())]);
    }

    #[test]
    fn a_plugin_counts_only_while_it_is_switched_on() {
        let dir = tempfile::tempdir().unwrap();
        let plugin = dir.path().join("cache/p");
        std::fs::create_dir_all(dir.path().join("plugins")).unwrap();
        std::fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
        std::fs::write(plugin.join(".claude-plugin/plugin.json"), r#"{"hooks":"./own.json"}"#).unwrap();
        let installed = json!({ "plugins": { "p@m": [{ "installPath": plugin }] } });
        std::fs::write(dir.path().join("plugins/installed_plugins.json"), installed.to_string()).unwrap();
        assert!(plugin_files(dir.path(), &[json!({})]).is_empty());
        let on = json!({ "enabledPlugins": { "p@m": true } });
        let files = plugin_files(dir.path(), &[on]);
        assert!(files.contains(&plugin.join("hooks/hooks.json")) && files.contains(&plugin.join("./own.json")));
    }
}
