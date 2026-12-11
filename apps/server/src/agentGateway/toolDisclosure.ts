// FILE: toolDisclosure.ts
// Purpose: Groups of Saint gateway tools that are not advertised to every
//          session. They stay callable through one dispatcher tool, so a
//          session pays prompt tokens only for the tools it actually reads.
// Layer: Agent gateway tools

/** Lists the hidden groups and returns exact schemas for one group. */
export const SAINT_TOOLS_INDEX_TOOL = "saint_tools";
/** Calls a hidden tool by exact name with the same checks as a direct call. */
export const SAINT_TOOL_DISPATCH_TOOL = "saint_tool_call";

export const SAINT_TOOL_GROUPS = [
  "browser",
  "device",
  "automation",
  "kanban",
  "todo",
  "hub",
  "flow",
  "diagnostics",
  "debug",
  "visual",
  "e2e",
] as const;

export type SaintToolGroup = (typeof SAINT_TOOL_GROUPS)[number];

export const SAINT_TOOL_GROUP_SUMMARIES: Readonly<Record<SaintToolGroup, string>> = {
  browser:
    "Saint's shared in-app browser (browser_*): open, navigate, run page scripts, screenshot.",
  device: "iOS simulator control (device_*).",
  automation: "Create, update, list, view, and cancel Saint automations.",
  kanban: "Kanban board cards: read, create, move, edit, delete.",
  todo: "The user's Tasks list: add, list, edit to-dos.",
  hub: "Hub/project coordination: overview, tasks, documents, memory, library.",
  flow: "Saint flows: templates, start, status, handoff, and step messaging.",
  diagnostics: "Thread activity, durable events, runtime events, and forensic diagnosis.",
  debug: "Live JavaScript/TypeScript DAP debug sessions.",
  visual: "saint_show_visual: render a chart, table, or comparison in the reply.",
  e2e: "saint_e2e_review: Saint's E2E testing workflow (explicit E2E requests only).",
};

const AUTOMATION_GROUP_TOOLS = new Set([
  "saint_create_automation",
  "saint_update_automation",
  "saint_list_automations",
  "saint_view_automation",
  "saint_cancel_automation",
]);

const FLOW_GROUP_TOOLS = new Set([
  "saint_flow_templates",
  "saint_flow_start",
  "saint_flow_status",
  "saint_flow_done",
  "saint_fork_continue",
  "saint_ask",
  "saint_tell",
  "saint_claim",
  "saint_reply",
  "saint_get",
]);

const DIAGNOSTIC_GROUP_TOOLS = new Set([
  "saint_read_thread_activity",
  "saint_read_thread_events",
  "saint_read_thread_runtime_events",
  "saint_diagnose_thread",
]);

/**
 * The hideable group of a gateway tool, or null for core tools every session
 * keeps (thread coordination, capabilities, LSP, automation run reporting).
 */
export function saintToolGroupFor(name: string): SaintToolGroup | null {
  if (name.startsWith("browser_")) return "browser";
  if (name.startsWith("device_")) return "device";
  if (AUTOMATION_GROUP_TOOLS.has(name)) return "automation";
  if (name.includes("kanban")) return "kanban";
  if (/^saint_(?:create|list|update)_todos?$/.test(name)) return "todo";
  if (name.startsWith("saint_project_") || name.startsWith("saint_hub_")) return "hub";
  if (FLOW_GROUP_TOOLS.has(name)) return "flow";
  if (DIAGNOSTIC_GROUP_TOOLS.has(name)) return "diagnostics";
  if (name.startsWith("saint_debug_")) return "debug";
  if (name === "saint_show_visual") return "visual";
  if (name === "saint_e2e_review") return "e2e";
  return null;
}

export function isSaintToolGroup(value: unknown): value is SaintToolGroup {
  return typeof value === "string" && (SAINT_TOOL_GROUPS as readonly string[]).includes(value);
}
