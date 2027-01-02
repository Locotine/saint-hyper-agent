//! The host policy Saint gives every provider session, and the Claude subagents it registers
//! (TypeScript `agentGateway/harnessPolicy.ts`, `ClaudeAdapter.buildClaudeSdkSubagents` and
//! `@saint/shared/agentMentions`).
//!
//! The policy is truthful about this server: sessions with the thread-scoped Saint gateway get
//! the gateway-control rules, but only for tools this server serves (no device tools). Sessions without it are told
//! they cannot create or change Saint threads, projects, or automations.

use serde_json::{json, Map, Value};

pub const SAINT_HARNESS_POLICY_VERSION: &str = "2026-12-31.1";

const FOCUS_CONTRACT: &str = "Work directly: do not restate the request or files you just read; call a tool instead of speculating; batch independent reads and searches in one turn; once checks pass, stop and report. Choose the simplest solution that fully meets the request: reuse what exists and add no unrequested option, layer, or dependency, but never drop a required case, error check, or test. Before changing behavior, find what the code around it guarantees and keep it; prove a fix or feature with a check that failed without it.";

/// Models with their own file tools (Claude above all) never call Saint's unless a rule names the
/// built-in tool each one replaces. Only for a full-access session: elsewhere each Saint tool may
/// ask the user first, while the provider's own reads do not.
const WORKSPACE_FILE_RULE: &str = "Workspace files: from the first call, use Saint's tools, not your built-in ones or a shell command that prints or writes files: saint_code_search, not Grep/Glob/rg; saint_code_read, not Read/cat/sed/Get-Content; saint_patch_lines, saint_patch_symbol, saint_patch_json, or saint_replace_in_files, not Edit/apply_patch/sed; saint_write_file or saint_batch's newFiles, not Write or heredoc; saint_run_check for tests, type checks, lint, and builds, not Bash. Take few rounds, each one saint_batch: first all you need to know (saint_repo_map if unfamiliar, the failing check, several searches at once), then all new files (newFiles), edits, tests, and docs, ending with the check that proves them. Run git, and other commands Saint has no tool for, in your own shell. Outside files: absolute path. Use built-in tools only for images, PDFs, and notebooks, or after a Saint tool returned an error you cannot correct.";

/// The part of the rule above for commands, and what it says where Saint runs them.
const OWN_SHELL_RULE: &str = "Run git, and other commands Saint has no tool for, in your own shell.";
const SAINT_SHELL_RULE: &str = "Run git and every other command with saint_shell, in a saint_batch with whatever does not wait for its result; Bash only with run_in_background:true, for what outlives the turn or five minutes.";

/// On Windows Claude also has PowerShell, and writes its commands for the shell it thinks it has.
const GIT_BASH_RULE: &str = " saint_shell is Git Bash: write POSIX commands; PowerShell only for its cmdlets.";

/// Files outside the workspace, and what the rule says where the user made rules for Claude's tools.
const OUTSIDE_RULE: &str = "Outside files: absolute path. Use built-in tools only for images,";
const OWN_FILES_RULE: &str = "Use built-in tools only for files outside the workspace, images,";

/// What a provider session can reach (TypeScript `SaintHarnessCapabilities`).
#[derive(Clone, Copy, Debug, Default)]
pub struct HarnessCapabilities {
    /// The thread-scoped Saint gateway MCP is mounted for this session.
    pub gateway_control: bool,
    /// The session has `workspace:write`, so the Saint patch tools are advertised.
    pub workspace_write: bool,
    /// The desktop app's browser is within reach, so `browser_*` and the E2E workflow are served.
    pub browser: bool,
    /// Commands run with `saint_shell`.
    pub shell: bool,
    /// Saint's file tools reach files outside the workspace.
    pub outside_files: bool,
    /// A `saint_batch` can end the turn with its `reply`.
    pub reply: bool,
}

impl HarnessCapabilities {
    /// TypeScript `providerHasSaintGatewayControl`.
    pub fn for_provider(
        provider: &str,
        gateway_mounted: bool,
        workspace_write: bool,
        browser: bool,
    ) -> Self {
        Self {
            gateway_control: gateway_mounted
                && crate::provider_instances::PROVIDER_KINDS.contains(&provider),
            workspace_write,
            browser,
            shell: false,
            outside_files: true,
            reply: false,
        }
    }
}

/// The gateway-control rules of TypeScript `renderSaintHarnessPolicy`, limited to the tools
/// this server serves.
fn gateway_control_lines(workspace_write: bool, browser: bool) -> Vec<&'static str> {
    let mut lines = vec![
        "Use saint_* tools for Saint threads, projects, automations, and coordination; each tool's description holds its rules.",
    ];
    if workspace_write {
        lines.push(WORKSPACE_FILE_RULE);
    }
    // Every session gets grouped tool disclosure (TypeScript's default).
    lines.push(if browser {
        "Unlisted tools (browser_*, saint_show_visual): read saint_tools {group}, then saint_tool_call {name, arguments}."
    } else {
        "Unlisted tools (saint_show_visual): read saint_tools {group}, then saint_tool_call {name, arguments}."
    });
    lines.extend([
        "For multi-step queries, joins, or api.connectors.*, call saint_api_execute; saint_api_search only for what its index does not list.",
    ]);
    if browser {
        lines.extend([
            "Report completion briefly: outcome, checks, limitations. Embed generated images, and an inspected browser_screenshot({kind:'proof'}) of a completed flow, as ![Result description](/absolute/path.png). No secrets or invented proof.",
            "Call saint_e2e_review only when explicitly asked for E2E tests.",
            "For Saint's integrated, embedded, or in-app browser, named in any language, use browser_* on your own; never substitute Chrome, Computer Use, Playwright, or OS automation, or change the user's active chat.",
        ]);
    } else {
        lines.extend([
            "Report completion briefly: outcome, checks, limitations. Embed generated images as ![Result description](/absolute/path.png). No secrets or invented proof.",
            "Saint's in-app browser is out of this session's reach, because the session does not run on the computer of the Saint desktop app. If the user asks for it, say so.",
        ]);
    }
    lines.extend([
        "Diagnose threads with saint_diagnose_thread and the saint_read_thread* tools before SQLite or process logs.",
        "After creating a pull request for this thread's own deliverable, call saint_set_thread_pull_request.",
        "Provider-native subagent or Task tools do not create Saint threads; never substitute them when the user asks for Saint threads.",
        "In a Hub, the coordinator routes work and owns automations; workers cannot create or message threads.",
        "For several threads, submit one saint_create_threads plan with exactly the requested count. If it fails before returning an operationId, correct it and reuse its requestId; after an operationId, retry the same requestId and exact plan. No replacement threads without a new user request.",
        "Take provider, model, and options only from saint_capabilities; never guess or silently substitute.",
        "For results, repeat saint_wait_for_threads with runIds until allTerminal, then synthesize. Await native subagents.",
        "When a chart, table, or comparison says more than prose, call saint_show_visual and place its block in your reply.",
    ]);
    lines
}

/// One policy text for a provider session (TypeScript `renderSaintHarnessPolicy`).
pub fn render_saint_harness_policy(capabilities: HarnessCapabilities) -> String {
    let mut lines = vec![
        format!("[Saint harness policy {SAINT_HARNESS_POLICY_VERSION}]"),
        "You are running inside Saint, the host and harness of this session.".to_string(),
        "Name workspace files by relative path in backticks, such as `src/config.ts:42`, which Saint makes a link; link other known files as [config.ts](file:///absolute/path/config.ts). Never invent a path.".to_string(),
        "Use a ```mermaid fence when a flow, sequence, state machine, or architecture is clearer as a diagram (at most 50,000 characters and 500 edges).".to_string(),
        "Saint collapses progress and tools under \"Worked for...\", so the final response must restate every needed scope, plan, decision, result, caveat, instruction, or question. Never request approval of \"this\" or \"the above\".".to_string(),
        "For a genuine decision, prefer a structured user-input tool when available, with all decision context in its question or card.".to_string(),
        "Think in the user's language.".to_string(),
        FOCUS_CONTRACT.to_string(),
    ];
    if capabilities.gateway_control {
        lines.extend(
            gateway_control_lines(capabilities.workspace_write, capabilities.browser)
                .into_iter()
                .map(str::to_string),
        );
    } else {
        lines.push("Saint MCP control is unavailable in this provider session. Do not claim that Saint threads, projects, or automations were created or changed.".to_string());
        lines.push("Provider-native subagent or Task tools do not create Saint threads. If the user explicitly requests Saint resource management, explain that this session cannot perform it.".to_string());
    }
    lines.join("\n")
}

/// The private host-context block a provider without a system-prompt option gets once, at the
/// start of its session (TypeScript `takeSaintHarnessPolicyForSession`), and Computer's guidance
/// with each turn that has those tools.
pub fn saint_host_context(text: &str) -> String {
    format!("<saint_host_context>\n{text}\n</saint_host_context>")
}

/// What the user wrote in a message that Saint sent with its context in front.
pub fn without_host_context(message: &str) -> &str {
    let after = message
        .trim_start()
        .strip_prefix("<saint_host_context>")
        .and_then(|rest| rest.split_once("</saint_host_context>"));
    after.map_or(message, |(_, said)| said.trim_start())
}

/// The policy for Codex, and how its tools are reached (TypeScript `codexAppServerManager.ts`):
/// Codex runs them inside its own code tool, and the model otherwise concludes that a tool it
/// cannot see by name does not exist. It stands in the message, not in the collaboration mode's
/// instructions, because Codex does not give those to its GPT-6 models.
pub(crate) fn codex_harness_instructions(capabilities: HarnessCapabilities) -> String {
    let policy = render_saint_harness_policy(capabilities);
    if !capabilities.gateway_control {
        return policy;
    }
    let writes = if capabilities.workspace_write {
        CODEX_WRITE_ARGUMENTS
    } else {
        ""
    };
    let routing = if capabilities.browser {
        CODEX_TOOL_ROUTING.to_string()
    } else {
        CODEX_TOOL_ROUTING
            .replace("browser_*, ", "")
            .replace(", visual, e2e)", ", visual)")
            .replace(
                "{name: \"browser_open\", arguments: {url: \"https://example.com\"}}",
                "{name: \"saint_list_automations\", arguments: {}}",
            )
    };
    format!("{routing} {writes}\n\n{policy}")
}

const CODEX_TOOL_ROUTING: &str = "## Saint tool routing\n\nEvery saint_* tool named below is already callable on the MCP server `saint`. Inside `functions.exec` each one is `tools.mcp__saint__<name>`, for example `const r = await tools.mcp__saint__saint_code_read({path: \"src/a.ts\", mode: \"lines\"}); text(r.structuredContent ?? r);`. Tools of a hidden group (browser_*, automations, kanban, to-dos, flows, diagnostics, debug, visual, e2e) run through the dispatcher: `await tools.mcp__saint__saint_tool_call({name: \"browser_open\", arguments: {url: \"https://example.com\"}})`. Their schemas are not shown to you, so use exactly these argument names: saint_repo_map({}); saint_code_read({path, mode: \"lines\"|\"outline\"|\"symbol\", start?, end?, symbol?}) returns lines such as `42#a3|code`; saint_code_search({query}). For any other tool read saint_tools({name}) first. Never report a Saint tool as unavailable before one of these calls failed. Print one representation; errors may only have `content` and `isError`. Forward screenshots with `image(block)`, never as base64 text.";

const CODEX_WRITE_ARGUMENTS: &str = "Arguments of the tools that change files: saint_patch_lines({path, edits: [{start: \"42#a3\", end?: \"44#k2\", content}]}) replaces lines, with after or before instead of start it inserts; saint_patch_symbol({path, symbol, content}); saint_write_file({path, content}); saint_run_check({command: \"npx\", args: [\"tsc\", \"-p\", \".\"]}); saint_batch({calls: [{tool: \"saint_code_read\", arguments: {path}}]}).";

/// Claude Code tells a session in bypass permissions mode, after this prompt, that it can read and
/// change files through Bash. Sessions that got that note hardly used Saint's file tools.
const CLAUDE_SHELL_NOTE: &str = "Claude Code may add that in bypass permissions mode Bash is fine for file work. It does not know Saint's tools: the workspace files rule stands.";

/// Every further round sends the whole conversation again. `rpc/orchestration/batch_reply.rs` ends
/// the turn.
const CLAUDE_LAST_ROUND: &str = "Finish in the round that does the work, in every turn: the saint_batch that makes the last changes and runs the checks that prove them also carries your complete final answer as `reply`. If everything passes, the user gets it and the turn is over; never add a round only to confirm or summarize.";
const CLAUDE_RED_FIRST: &str = "To show that a test fails without the fix, put the test, its check with `expectFailure`, the fix and the final check in that order in one batch.";

/// Claude's `--append-system-prompt` (TypeScript `buildEmbeddedClaudeSystemPromptAppend`).
pub fn claude_system_prompt_append(capabilities: HarnessCapabilities) -> String {
    let works = capabilities.gateway_control && capabilities.workspace_write;
    let mut policy = render_saint_harness_policy(capabilities);
    if capabilities.shell {
        let windows = if cfg!(windows) { GIT_BASH_RULE } else { "" };
        policy = policy.replace(OWN_SHELL_RULE, &format!("{SAINT_SHELL_RULE}{windows}"));
    }
    if !capabilities.outside_files {
        policy = policy.replace(OUTSIDE_RULE, OWN_FILES_RULE);
    }
    [
        "Saint is a coding app that embeds the Claude Agent SDK; do not present it as Claude Code unless the user asks about Claude Code.",
        "The current working directory is the active workspace: for questions about the project, inspect it before asking the user where to look.",
        "When spawning subagents, set the Agent tool's `model` to match the task: mechanical work → haiku, standard work → sonnet, hard reasoning → opus or fable. Leave reasoning effort out: Saint matches it to each task.",
        "Honor the user's explicit model or effort for a subagent verbatim; set an effort with the subagent type worker-low, worker-medium, worker-high, or worker-xhigh.",
        &policy,
        if works && capabilities.reply { CLAUDE_LAST_ROUND } else { "" },
        if works { CLAUDE_RED_FIRST } else { "" },
        if works { CLAUDE_SHELL_NOTE } else { "" },
    ]
    .join("\n")
}

struct ClaudeSubagent {
    /// Every `@alias` that names this agent; the first is its agent name.
    aliases: &'static [&'static str],
    description: &'static str,
    prompt: &'static str,
    tools: &'static [&'static str],
    model: &'static str,
}

const CLAUDE_SUBAGENTS: &[ClaudeSubagent] = &[
    ClaudeSubagent {
        aliases: &["explore"],
        description: "Read-only codebase explorer. Use for file discovery, code search, and gathering context before implementation.",
        prompt: "You are a focused codebase exploration specialist. Search broadly, gather the most relevant findings, and return a concise summary with the key files, evidence, and risks. Do not make code changes.",
        tools: &["Read", "Grep", "Glob"],
        model: "haiku",
    },
    ClaudeSubagent {
        aliases: &["review", "reviewer"],
        description: "Bug and risk reviewer. Use for code review, regression hunting, and edge-case analysis.",
        prompt: "You are a senior code reviewer. Focus on behavioral regressions, correctness bugs, edge cases, and missing tests. Return findings first, then open questions, then a brief summary.",
        tools: &["Read", "Grep", "Glob"],
        model: "sonnet",
    },
    ClaudeSubagent {
        aliases: &["build", "implement"],
        description: "Implementation teammate. Use for scoped code changes, debugging, and hands-on execution tasks.",
        prompt: "You are an implementation-focused coding teammate. Make targeted changes, validate assumptions with the available tools, and return a short implementation summary plus any remaining risks.",
        tools: &["Read", "Grep", "Glob", "Bash", "Edit", "Write", "MultiEdit"],
        model: "sonnet",
    },
    ClaudeSubagent {
        aliases: &["plan", "planner"],
        description: "Planning specialist. Use for breaking work into steps, evaluating approaches, and preparing execution plans.",
        prompt: "You are a planning specialist. Clarify goals, evaluate tradeoffs, identify edge cases, and return a concrete ordered plan with the main risks called out explicitly.",
        tools: &["Read", "Grep", "Glob", "TodoWrite"],
        model: "sonnet",
    },
];

const SAINT_READ_TOOLS: [&str; 3] = [
    "mcp__saint__saint_repo_map",
    "mcp__saint__saint_code_read",
    "mcp__saint__saint_code_search",
];
const SAINT_WRITE_TOOLS: [&str; 8] = [
    "mcp__saint__saint_batch",
    "mcp__saint__saint_write_file",
    "mcp__saint__saint_patch_lines",
    "mcp__saint__saint_patch_symbol",
    "mcp__saint__saint_patch_json",
    "mcp__saint__saint_replace_in_files",
    "mcp__saint__saint_run_check",
    "mcp__saint__saint_shell",
];

const CLAUDE_WORKER_EFFORT_TIERS: [&str; 4] = ["low", "medium", "high", "xhigh"];
const CLAUDE_WORKER_PROMPT: &str = "You are a general-purpose worker agent. Complete the assigned task end to end with the available tools, then return a concise report covering what you did, key findings, and any remaining risks.";

/// Claude's `--agents` JSON: the Saint subagents plus one general worker per effort tier, since
/// the Agent tool takes a `model` but no effort.
pub fn claude_subagents() -> Value {
    let mut agents = Map::new();
    for agent in CLAUDE_SUBAGENTS {
        // A `tools` list hides everything it does not name, Saint's tools too.
        let mut tools = agent.tools.to_vec();
        tools.extend(SAINT_READ_TOOLS);
        if tools.contains(&"Edit") {
            tools.extend(SAINT_WRITE_TOOLS);
        }
        agents.insert(
            agent.aliases[0].to_string(),
            json!({
                "description": agent.description,
                "prompt": agent.prompt,
                "tools": tools,
                "model": agent.model,
            }),
        );
    }
    for tier in CLAUDE_WORKER_EFFORT_TIERS {
        agents.insert(
            format!("worker-{tier}"),
            json!({
                "description": format!("Worker at {tier} effort; only when the user asks for it"),
                "prompt": CLAUDE_WORKER_PROMPT,
                "effort": tier,
            }),
        );
    }
    Value::Object(agents)
}

/// The model one of Saint's own subagents runs with unless its launch names another.
pub fn claude_subagent_model(name: &str) -> Option<&'static str> {
    let mut agents = CLAUDE_SUBAGENTS.iter();
    Some(agents.find(|agent| agent.aliases[0] == name)?.model)
}

fn claude_subagent_for_alias(alias: &str) -> Option<&'static str> {
    CLAUDE_SUBAGENTS
        .iter()
        .find(|agent| agent.aliases.contains(&alias))
        .map(|agent| agent.aliases[0])
}

/// `/name` followed by whitespace or the end: a native slash command, which must start the
/// payload. A path such as `/Users/me/x` continues with another slash and is model input.
pub fn is_native_slash_command(text: &str) -> bool {
    let Some(rest) = text.trim().strip_prefix('/') else {
        return false;
    };
    let name: &str = rest.split(char::is_whitespace).next().unwrap_or_default();
    !name.is_empty() && !name.contains('/')
}

/// Rewrites inline `@alias(task)` directives into explicit Agent-tool instructions
/// (TypeScript `buildClaudeSubagentPrompt`). Text without directives comes back unchanged.
pub fn claude_subagent_prompt(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let is_alias_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    let mut directives: Vec<(&'static str, String)> = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] != '@' || (index > 0 && !chars[index - 1].is_whitespace()) {
            index += 1;
            continue;
        }
        let mut alias_end = index + 1;
        while alias_end < chars.len() && is_alias_char(chars[alias_end]) {
            alias_end += 1;
        }
        let alias: String = chars[index + 1..alias_end].iter().collect();
        let agent = claude_subagent_for_alias(&alias);
        if alias.is_empty() || chars.get(alias_end) != Some(&'(') || agent.is_none() {
            index += 1;
            continue;
        }
        let (mut depth, mut cursor) = (1usize, alias_end + 1);
        while cursor < chars.len() {
            match chars[cursor] {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            cursor += 1;
        }
        if cursor >= chars.len() {
            index += 1;
            continue;
        }
        let task: String = chars[alias_end + 1..cursor].iter().collect();
        let task = task.trim();
        if !task.is_empty() {
            directives.push((agent.unwrap_or_default(), task.to_string()));
        }
        index = cursor + 1;
    }
    if directives.is_empty() {
        return text.to_string();
    }
    let directive_lines = directives
        .iter()
        .enumerate()
        .map(|(i, (agent, task))| {
            format!(
                "{}. Use the \"{agent}\" agent for this task:\n{task}",
                i + 1
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    [
        "The user included inline subagent directives in the form @alias(task).",
        "Execute each directive explicitly via the Agent tool using the named subagent below.",
        "After the delegated work completes, continue with the overall request and synthesize the results.",
        "Do not echo the literal @alias(task) syntax back to the user unless it is directly relevant.",
        "",
        "Inline directives:",
        &directive_lines,
        "",
        "Original user prompt:",
        text,
    ]
    .join("\n")
}

/// Writes `contents` once to a content-addressed file under the temp folder and returns its
/// path, for CLI options that read a file. Same contents, same file, so nothing piles up.
pub fn content_file(extension: &str, contents: &str) -> Option<std::path::PathBuf> {
    use sha2::{Digest, Sha256};
    let digest = hex::encode(Sha256::digest(contents.as_bytes()));
    let dir = std::env::temp_dir().join("saint-provider-context");
    let path = dir.join(format!("{}.{extension}", &digest[..24]));
    if std::fs::read_to_string(&path).ok().as_deref() == Some(contents) {
        return Some(path);
    }
    std::fs::create_dir_all(&dir).ok()?;
    let partial = dir.join(format!(
        "{}.{}.partial",
        &digest[..24],
        uuid::Uuid::new_v4()
    ));
    std::fs::write(&partial, contents).ok()?;
    if std::fs::rename(&partial, &path).is_err() {
        let _ = std::fs::remove_file(&partial);
        // Another turn wrote the same contents first.
        if std::fs::read_to_string(&path).ok().as_deref() != Some(contents) {
            return None;
        }
    }
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subagents_match_the_typescript_registry() {
        let agents = claude_subagents();
        let mut names: Vec<&str> = agents
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "build",
                "explore",
                "plan",
                "review",
                "worker-high",
                "worker-low",
                "worker-medium",
                "worker-xhigh"
            ]
        );
        assert_eq!(agents["explore"]["model"], "haiku");
        assert_eq!(agents["worker-high"]["effort"], "high");
        assert!(agents["worker-high"].get("model").is_none());
    }

    #[test]
    fn inline_directives_become_agent_instructions() {
        assert_eq!(claude_subagent_prompt("no directives"), "no directives");
        assert_eq!(
            claude_subagent_prompt("mail me@review(x)"),
            "mail me@review(x)"
        );
        assert_eq!(claude_subagent_prompt("@unknown(x)"), "@unknown(x)");
        let prompt =
            claude_subagent_prompt("Do it @reviewer(check (nested) code) then @build( fix )");
        assert!(prompt.contains("1. Use the \"review\" agent for this task:\ncheck (nested) code"));
        assert!(prompt.contains("2. Use the \"build\" agent for this task:\nfix"));
        assert!(prompt.ends_with(
            "Original user prompt:\nDo it @reviewer(check (nested) code) then @build( fix )"
        ));
    }

    #[test]
    fn native_slash_commands_are_recognized() {
        assert!(is_native_slash_command("/compact"));
        assert!(is_native_slash_command("  /design now"));
        assert!(!is_native_slash_command("/Users/me/x is odd"));
        assert!(!is_native_slash_command("hello /compact"));
    }

    #[test]
    fn content_files_are_reused() {
        let a = content_file("txt", "saint test contents").unwrap();
        let b = content_file("txt", "saint test contents").unwrap();
        assert_eq!(a, b);
        assert_eq!(std::fs::read_to_string(a).unwrap(), "saint test contents");
    }

    #[test]
    fn claude_subagents_reach_the_saint_file_tools() {
        let agents = claude_subagents();
        let has = |agent: &str, tool: &str| {
            let tools = agents[agent]["tools"].as_array().unwrap();
            let name = format!("mcp__saint__{tool}");
            tools.iter().any(|t| *t == name.as_str())
        };
        for agent in ["explore", "review", "build", "plan"] {
            assert!(has(agent, "saint_code_read"), "{agent}");
            assert_eq!(has(agent, "saint_patch_lines"), agent == "build", "{agent}");
        }
        // A worker has no list, so it inherits every tool.
        assert!(agents["worker-low"].get("tools").is_none());
    }

    #[test]
    fn policy_is_truthful_about_gateway_control() {
        let none = render_saint_harness_policy(HarnessCapabilities::default());
        assert!(none.starts_with("[Saint harness policy 2026-12-31.1]"));
        assert!(none.contains("Saint MCP control is unavailable"));
        assert!(none.contains("```mermaid fence"));
        assert!(!none.contains("saint_repo_map"));

        let with_browser =
            |provider, writable| HarnessCapabilities::for_provider(provider, true, writable, true);
        let read_only = with_browser("codex", false);
        let policy = render_saint_harness_policy(read_only);
        assert!(!policy.contains("Saint MCP control is unavailable"));
        assert!(policy.contains("saint_create_threads plan"));
        assert!(!policy.contains("saint_repo_map") && !policy.contains("saint_code_read"));
        // Tools this server does not serve are never advertised.
        assert!(policy.contains("saint_tool_call {name, arguments}"));
        assert!(!policy.contains("device_"));
        assert!(policy.contains("browser_*") && policy.contains("saint_e2e_review"));

        let writable = with_browser("claudeAgent", true);
        let policy = render_saint_harness_policy(writable);
        assert!(policy.contains("saint_patch_symbol") && policy.contains("saint_run_check"));
        assert!(claude_system_prompt_append(writable).ends_with(CLAUDE_SHELL_NOTE));
        assert!(!claude_system_prompt_append(read_only).contains(CLAUDE_SHELL_NOTE));
        let codex = codex_harness_instructions(writable);
        assert!(codex.contains("tools.mcp__saint__saint_tool_call(") && codex.ends_with(&policy));
        assert!(codex.contains("saint_patch_lines({path"));
        assert!(!codex_harness_instructions(read_only).contains("saint_patch_lines"));
        // Without a desktop app nothing may send an agent to its browser.
        let no_app = HarnessCapabilities {
            browser: false,
            ..writable
        };
        let text = codex_harness_instructions(no_app);
        assert!(
            !text.contains("browser_") && !text.contains("e2e"),
            "{text}"
        );
        assert!(text.contains("in-app browser is out of this session's reach"));
        assert!(text.contains("saint_list_automations") && text.contains("saint_create_threads"));
        let without = codex_harness_instructions(HarnessCapabilities::default());
        assert!(!without.contains("mcp__saint__"));
        assert!(!HarnessCapabilities::for_provider("gemini", true, true, true).gateway_control);
        let context = saint_host_context(&render_saint_harness_policy(writable));
        assert!(context.starts_with("<saint_host_context>\n"));
        assert_eq!(
            without_host_context(&format!("{context}\n\nhello")),
            "hello"
        );
        assert_eq!(without_host_context(" as is"), " as is");
    }
}
