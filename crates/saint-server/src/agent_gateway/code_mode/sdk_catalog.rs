//! The `api.saint.*` and `api.connectors.*` methods a session may call, built from the tools
//! it is permitted (TypeScript `sdkCatalog.ts`): searchable through `saint_api_search`,
//! callable in `saint_api_execute`, and summarized in the latter's description.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use super::super::{tool_disclosure, GatewayTool};
use super::schema_ts;

const INDEX_MAX_CHARS: usize = 2_400;

pub(super) struct SdkEntry {
    /// The connector the method belongs to; `None` for `api.saint.*`.
    pub connector: Option<ConnectorRef>,
    pub namespace: String,
    aliases: Vec<String>,
    pub method: String,
    pub tool_name: String,
    pub description: String,
    pub input_schema: Value,
    pub read_only: bool,
    pub destructive: bool,
}

#[derive(Clone)]
pub(super) struct ConnectorRef {
    pub id: String,
    pub server_name: String,
}

/// A connector and the tool definitions it listed.
pub(super) struct ConnectorTools {
    pub connector: ConnectorRef,
    pub tools: Vec<Value>,
}

impl SdkEntry {
    fn root(&self) -> &'static str {
        root_name(self.connector.is_some())
    }

    pub(super) fn sdk_path(&self) -> String {
        format!("api.{}.{}.{}", self.root(), self.namespace, self.method)
    }

    fn in_namespace(&self, connectors: bool, namespace: &str) -> bool {
        self.connector.is_some() == connectors
            && (self
                .aliases
                .iter()
                .any(|a| a.eq_ignore_ascii_case(namespace))
                || self
                    .connector
                    .as_ref()
                    .is_some_and(|c| c.server_name.eq_ignore_ascii_case(namespace)))
    }
}

pub(super) fn root_name(connectors: bool) -> &'static str {
    if connectors {
        "connectors"
    } else {
        "saint"
    }
}

fn camel_identifier(raw: &str) -> String {
    let mut out = String::new();
    for part in raw
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
    {
        let lower = part.to_ascii_lowercase();
        if out.is_empty() {
            out.push_str(&lower);
        } else {
            out.push_str(&lower[..1].to_ascii_uppercase());
            out.push_str(&lower[1..]);
        }
    }
    if out.is_empty() {
        return "callTool".to_string();
    }
    if out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    out
}

fn namespace_slug(raw: &str) -> String {
    let slug = raw
        .to_lowercase()
        .split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit()))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("_");
    if slug.is_empty() {
        return "server".to_string();
    }
    if slug.starts_with(|c: char| c.is_ascii_digit()) {
        return format!("_{slug}");
    }
    slug
}

/// The namespace a Saint tool is listed under, and its name there.
fn classify(name: &str) -> (&'static str, &str) {
    let short = name.strip_prefix("saint_").unwrap_or(name);
    let after = |prefix: &str| name.strip_prefix(prefix).unwrap_or(short);
    if let Some(method) = name.strip_prefix("saint_lsp_") {
        return ("lsp", method);
    }
    if matches!(
        name,
        "saint_repo_map"
            | "saint_code_read"
            | "saint_code_search"
            | "saint_write_file"
            | "saint_patch_lines"
            | "saint_patch_symbol"
            | "saint_patch_json"
            | "saint_replace_in_files"
            | "saint_batch"
            | "saint_run_check"
    ) {
        return ("code", after("saint_code_"));
    }
    match tool_disclosure::group_for(name) {
        Some("browser") => ("browser", after("browser_")),
        Some("device") => ("device", after("device_")),
        Some("debug") => ("debug", after("saint_debug_")),
        Some("diagnostics") => ("diagnostics", short),
        Some("hub") => ("hub", after("saint_hub_")),
        Some("kanban") => ("kanban", short),
        Some("todo") => ("todos", short),
        Some("automation") => ("automations", short),
        Some("flow") => ("flow", after("saint_flow_")),
        Some("visual") => ("visual", "show"),
        Some("e2e") => ("e2e", "review"),
        _ if name.contains("automation") => ("automations", short),
        _ => ("threads", short),
    }
}

fn unique_method(raw: &str, taken: &mut HashSet<String>) -> String {
    let mut base = camel_identifier(raw);
    // `call` is the escape hatch.
    if base == "call" {
        base = "callTool".to_string();
    }
    let mut name = base.clone();
    let mut suffix = 2;
    while !taken.insert(name.clone()) {
        name = format!("{base}{suffix}");
        suffix += 1;
    }
    name
}

pub(super) fn saint_entries(tools: &[&GatewayTool]) -> Vec<SdkEntry> {
    let mut taken: HashMap<&str, HashSet<String>> = HashMap::new();
    tools
        .iter()
        .map(|tool| {
            let (namespace, method) = classify(tool.name());
            let annotations = &tool.definition["annotations"];
            SdkEntry {
                connector: None,
                namespace: namespace.to_string(),
                aliases: vec![namespace.to_string()],
                method: unique_method(method, taken.entry(namespace).or_default()),
                tool_name: tool.name().to_string(),
                description: tool.definition["description"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                input_schema: tool.definition["inputSchema"].clone(),
                read_only: annotations["readOnlyHint"] == true,
                destructive: annotations["destructiveHint"] == true,
            }
        })
        .collect()
}

pub(super) fn connector_entries(servers: &[ConnectorTools]) -> Vec<SdkEntry> {
    let mut entries = Vec::new();
    let mut used = HashSet::new();
    for server in servers {
        let full = namespace_slug(&server.connector.server_name);
        // `linear_connector` is called as `api.connectors.linear`.
        let short = full.strip_suffix("_connector").unwrap_or(&full);
        let primary = if used.contains(short) { &full } else { short };
        used.insert(primary.to_string());
        let mut aliases = vec![primary.to_string(), short.to_string(), full.clone()];
        // A shared server, `github_hub`, also answers to `github`.
        aliases.extend(full.strip_suffix("_hub").map(str::to_string));
        let mut taken = HashSet::new();
        for tool in &server.tools {
            let name = tool["name"].as_str().unwrap_or_default();
            let destructive = tool["annotations"]["destructiveHint"] == true;
            entries.push(SdkEntry {
                connector: Some(server.connector.clone()),
                namespace: primary.to_string(),
                aliases: aliases.clone(),
                method: unique_method(name, &mut taken),
                tool_name: name.to_string(),
                description: tool["description"].as_str().unwrap_or_default().to_string(),
                input_schema: tool["inputSchema"].clone(),
                read_only: tool["annotations"]["readOnlyHint"] == true && !destructive,
                destructive,
            });
        }
    }
    entries
}

fn namespace_summary(key: &str) -> Option<&'static str> {
    Some(match key {
        "saint.threads" => "Projects, threads, messages, delegation, wait, and thread metadata.",
        "saint.diagnostics" => {
            "Thread activity, durable events, runtime events, and forensic diagnosis."
        }
        "saint.code" => {
            "Fast workspace repo map, code read/search, line/symbol/JSON patching, and checks."
        }
        "saint.lsp" => {
            "Warm TypeScript/JavaScript diagnostics, definitions, references, symbols, refactor."
        }
        "saint.hub" => "Hub and project coordination: overview, tasks, documents, memory, library.",
        "saint.kanban" => "Kanban board cards: list, create, move, edit, delete.",
        "saint.todos" => "User Tasks / to-do list items.",
        "saint.automations" => "Saint scheduled and event-driven automations and run reporting.",
        "saint.flow" => {
            "Multi-step flows, fork-continue, SAP coordination, and Ledger handle reader."
        }
        "saint.debug" => "Live JavaScript/TypeScript DAP debugging sessions.",
        "saint.visual" => "Inline visual charts, tables, comparisons, and interactive HTML blocks.",
        _ => return None,
    })
}

/// The entries by namespace, in catalog order.
fn grouped(entries: &[SdkEntry]) -> Vec<(String, Vec<&SdkEntry>)> {
    let mut groups: Vec<(String, Vec<&SdkEntry>)> = Vec::new();
    for entry in entries {
        let key = format!("{}.{}", entry.root(), entry.namespace);
        match groups.iter_mut().find(|(known, _)| *known == key) {
            Some((_, group)) => group.push(entry),
            None => groups.push((key, vec![entry])),
        }
    }
    groups
}

fn matches_namespace(entry: &SdkEntry, filter: &str) -> bool {
    entry.root() == filter
        || entry.aliases.iter().any(|alias| {
            alias.eq_ignore_ascii_case(filter)
                || format!("{}.{alias}", entry.root()).eq_ignore_ascii_case(filter)
        })
}

fn score(entry: &SdkEntry, tokens: &[&str], query: &str) -> u32 {
    if tokens.is_empty() {
        return 1;
    }
    let path = entry.sdk_path().to_lowercase();
    let method = entry.method.to_lowercase();
    let tool = entry.tool_name.to_lowercase();
    let namespace = format!("{}.{}", entry.root(), entry.namespace).to_lowercase();
    let description = entry.description.to_lowercase();
    let properties = entry.input_schema["properties"]
        .as_object()
        .map(|p| {
            p.keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase()
        })
        .unwrap_or_default();
    let mut total = 0;
    if tool == query || path.ends_with(&format!(".{query}")) {
        total += 120;
    }
    for token in tokens {
        if method == *token || tool == *token {
            total += 40;
        } else if method.contains(token) || tool.contains(token) {
            total += 24;
        }
        if namespace.contains(token)
            || entry
                .aliases
                .iter()
                .any(|a| a.to_lowercase().contains(token))
        {
            total += 18;
        }
        if properties.contains(token) {
            total += 10;
        }
        if description.contains(token) {
            total += 8;
        }
    }
    total
}

/// `saint_api_search`: the namespaces, or the signatures matching a query or namespace.
pub(super) fn search(entries: &[SdkEntry], args: &Value) -> Value {
    let text = |key: &str| args[key].as_str().unwrap_or_default().trim().to_lowercase();
    let query = text("query");
    let namespace = text("namespace");
    let namespace = namespace.strip_prefix("api.").unwrap_or(&namespace);
    if query.is_empty() && namespace.is_empty() {
        let namespaces: Vec<Value> = grouped(entries)
            .into_iter()
            .map(|(key, group)| {
                let summary = namespace_summary(&key).map_or_else(
                    || match &group[0].connector {
                        Some(c) => format!("Connected MCP server ({}).", c.server_name),
                        None => format!("{key} methods."),
                    },
                    str::to_string,
                );
                let sample: Vec<&str> = group.iter().take(6).map(|e| e.method.as_str()).collect();
                json!({
                    "namespace": key,
                    "summary": summary,
                    "methodCount": group.len(),
                    "sampleMethods": sample,
                })
            })
            .collect();
        return json!({
            "mode": "directory",
            "totalMethods": entries.len(),
            "namespaces": namespaces,
            "usage": "Pass { query } or { namespace } to inspect TypeScript signatures, then run composed async TypeScript in one turn via saint_api_execute({ code }).",
        });
    }

    let tokens: Vec<&str> = query
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|token| !token.is_empty())
        .collect();
    let mut scored: Vec<(u32, String, &SdkEntry)> = entries
        .iter()
        .filter(|entry| namespace.is_empty() || matches_namespace(entry, namespace))
        .map(|entry| (score(entry, &tokens, &query), entry.sdk_path(), entry))
        .filter(|(score, ..)| *score > 0)
        .collect();
    scored.sort_by_cached_key(|(score, path, _)| {
        (std::cmp::Reverse(*score), path.to_lowercase(), path.clone())
    });
    let limit = args["limit"].as_f64().unwrap_or(25.0).clamp(1.0, 40.0) as usize;
    let full = args["detail"] == "full";
    let declarations: Vec<String> = scored
        .iter()
        .take(limit)
        .map(|(_, _, entry)| schema_ts::method_declaration(entry, full))
        .collect();
    let mut escape_hatches = vec!["api.saint.call(mcpToolName, args)"];
    if entries.iter().any(|e| e.connector.is_some()) {
        escape_hatches.push("api.connectors.call(serverNameOrAlias, mcpToolName, args)");
    }
    json!({
        "mode": "results",
        "count": declarations.len(),
        "totalMatches": scored.len(),
        "truncated": scored.len() > declarations.len(),
        "declarations": declarations.join("\n\n"),
        "escapeHatches": escape_hatches,
    })
}

/// The method a guest call names, by SDK name or by MCP tool name.
pub(super) fn resolve<'a>(
    entries: &'a [SdkEntry],
    connectors: bool,
    namespace: &str,
    method: &str,
) -> Option<&'a SdkEntry> {
    if !connectors && namespace == "__call__" {
        return entries
            .iter()
            .find(|e| e.connector.is_none() && (e.tool_name == method || e.method == method));
    }
    let candidates = || {
        entries
            .iter()
            .filter(|e| e.in_namespace(connectors, namespace))
    };
    candidates()
        .find(|e| e.method == method)
        .or_else(|| candidates().find(|e| e.tool_name == method))
        .or_else(|| candidates().find(|e| e.method.eq_ignore_ascii_case(method)))
        .or_else(|| candidates().find(|e| e.tool_name.eq_ignore_ascii_case(method)))
}

pub(super) fn suggest_methods<'a>(
    entries: &'a [SdkEntry],
    connectors: bool,
    namespace: &str,
) -> Vec<&'a str> {
    entries
        .iter()
        .filter(|e| e.in_namespace(connectors, namespace))
        .take(10)
        .map(|e| e.method.as_str())
        .collect()
}

fn compact_call(entry: &SdkEntry) -> String {
    let Some(properties) = entry.input_schema["properties"]
        .as_object()
        .filter(|p| !p.is_empty())
    else {
        return format!("{}()", entry.method);
    };
    let required = schema_ts::required_keys(&entry.input_schema);
    // Required parameters come first, so the cut below never hides one.
    let (needed, optional): (Vec<&str>, Vec<&str>) = properties
        .keys()
        .map(String::as_str)
        .partition(|key| required.contains(key));
    let shown = needed.len().max(6);
    let params: Vec<String> = needed
        .iter()
        .map(|key| (*key).to_string())
        .chain(optional.iter().map(|key| format!("{key}?")))
        .take(shown)
        .collect();
    let more = if properties.len() > shown { ",..." } else { "" };
    format!("{}({{{}{more}}})", entry.method, params.join(","))
}

/// One line per namespace, for the description of `saint_api_execute`, so common calls need
/// no search first.
pub(super) fn compact_index(entries: &[SdkEntry]) -> String {
    let mut lines = Vec::new();
    let mut used = 0;
    let mut omitted = 0;
    for (key, group) in grouped(entries) {
        let methods: Vec<String> = group.into_iter().map(compact_call).collect();
        let line = format!("- api.{key}: {}", methods.join(", "));
        let length = line.chars().count() + 1;
        if used + length > INDEX_MAX_CHARS {
            omitted += 1;
            continue;
        }
        used += length;
        lines.push(line);
    }
    if omitted > 0 {
        lines.push(format!(
            "- (+{omitted} more namespaces: call saint_api_search)"
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connector(name: &str, tools: Value) -> ConnectorTools {
        ConnectorTools {
            connector: ConnectorRef {
                id: format!("id-{name}"),
                server_name: name.to_string(),
            },
            tools: tools.as_array().unwrap().clone(),
        }
    }

    #[test]
    fn tools_get_the_typescript_names() {
        let cases = [
            ("saint_list_threads", "threads", "listThreads"),
            ("saint_code_read", "code", "read"),
            ("saint_repo_map", "code", "repoMap"),
            ("saint_lsp_symbols", "lsp", "symbols"),
            ("saint_debug_start", "debug", "start"),
            ("saint_hub_list_work", "hub", "listWork"),
            ("saint_project_remember", "hub", "projectRemember"),
            ("saint_flow_start", "flow", "start"),
            ("saint_fork_continue", "flow", "forkContinue"),
            ("saint_list_todos", "todos", "listTodos"),
            (
                "saint_report_automation_result",
                "automations",
                "reportAutomationResult",
            ),
            (
                "saint_read_thread_runtime_events",
                "diagnostics",
                "readThreadRuntimeEvents",
            ),
            ("saint_show_visual", "visual", "show"),
        ];
        for (tool, namespace, method) in cases {
            let (found, raw) = classify(tool);
            assert_eq!(
                (found, camel_identifier(raw).as_str()),
                (namespace, method),
                "{tool}"
            );
        }
        assert_eq!(namespace_slug("  9 Lives! "), "_9_lives");
        assert_eq!(camel_identifier("--"), "callTool");
        let mut taken = HashSet::new();
        assert_eq!(unique_method("call", &mut taken), "callTool");
        assert_eq!(unique_method("call_tool", &mut taken), "callTool2");
    }

    #[test]
    fn connectors_are_searched_and_resolved_by_alias() {
        let schema = json!({
            "type": "object",
            "properties": { "o1": {}, "o2": {}, "o3": {}, "o4": {}, "o5": {}, "o6": {}, "reqA": {}, "reqB": {} },
            "required": ["reqA", "reqB"],
        });
        let entries = connector_entries(&[
            connector(
                "linear_connector",
                json!([
                    { "name": "list_issues", "description": "List issues.", "inputSchema": {}, "annotations": { "readOnlyHint": true } },
                    { "name": "create_issue", "description": "Create.", "inputSchema": schema, "annotations": { "readOnlyHint": true, "destructiveHint": true } },
                ]),
            ),
            connector("linear", json!([{ "name": "x", "inputSchema": {} }])),
        ]);
        assert_eq!(entries[0].sdk_path(), "api.connectors.linear.listIssues");
        assert!(entries[0].read_only && !entries[1].read_only);
        assert!(compact_index(&entries).contains("createIssue({reqA,reqB,o1?,o2?,o3?,o4?,...})"));

        for (namespace, method) in [
            ("linear", "listIssues"),
            ("Linear_Connector", "list_issues"),
            ("linear", "LISTISSUES"),
        ] {
            assert_eq!(
                resolve(&entries, true, namespace, method)
                    .unwrap()
                    .tool_name,
                "list_issues"
            );
        }
        assert!(resolve(&entries, false, "linear", "listIssues").is_none());
        assert_eq!(
            suggest_methods(&entries, true, "linear")[..2],
            ["listIssues", "createIssue"]
        );

        let directory = search(&entries, &json!({}));
        assert_eq!(directory["mode"], "directory");
        assert_eq!(
            directory["namespaces"][0]["summary"],
            "Connected MCP server (linear_connector)."
        );
        let found = search(&entries, &json!({ "query": "list issue", "limit": 1 }));
        assert_eq!(
            (&found["count"], &found["truncated"]),
            (&json!(1), &json!(true))
        );
        assert_eq!(
            found["declarations"],
            "// [read-only] List issues. (mcp: list_issues)\napi.connectors.linear.listIssues(input?: unknown): Promise<unknown>;"
        );
        let none = search(&entries, &json!({ "namespace": "api.saint" }));
        assert_eq!(none["totalMatches"], 0);
    }
}
