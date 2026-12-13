// FILE: sdkCatalog.ts
// Purpose: Compiles Saint gateway tools and 3rd-party MCP connector tools into
//          a unified, capability-filtered TypeScript SDK catalog searchable via
//          `saint_api_search` and callable inside `saint_api_execute`.
// Layer: Agent gateway Code Mode

import type { McpToolDefinition } from "../protocol.ts";
import {
  SAINT_TOOL_DISPATCH_TOOL,
  SAINT_TOOLS_INDEX_TOOL,
  saintToolGroupFor,
} from "../toolDisclosure.ts";
import { renderSdkMethodDeclaration } from "./jsonSchemaToTs.ts";

export const SAINT_API_SEARCH_TOOL = "saint_api_search";
export const SAINT_API_EXECUTE_TOOL = "saint_api_execute";

const EXCLUDED_META_TOOLS = new Set<string>([
  SAINT_API_SEARCH_TOOL,
  SAINT_API_EXECUTE_TOOL,
  SAINT_TOOLS_INDEX_TOOL,
  SAINT_TOOL_DISPATCH_TOOL,
]);

const SAINT_OMITTED_TOP_LEVEL_PROPS = new Set<string>(["toolSummary"]);

const FAST_CODE_TOOLS = new Set<string>([
  "saint_repo_map",
  "saint_code_read",
  "saint_code_search",
  "saint_write_file",
  "saint_patch_lines",
  "saint_patch_symbol",
  "saint_patch_json",
  "saint_replace_in_files",
  "saint_batch",
  "saint_run_check",
]);

export interface CodeModeSdkEntry {
  readonly root: "saint" | "connectors";
  readonly namespace: string;
  readonly namespaceAliases: ReadonlyArray<string>;
  readonly methodName: string;
  readonly sdkPath: string;
  readonly mcpToolName: string;
  readonly connectorId?: string;
  readonly serverName?: string;
  readonly description: string;
  readonly inputSchema: Record<string, unknown>;
  readonly readOnly: boolean;
  readonly destructive: boolean;
  readonly omitTopLevelProperties?: ReadonlySet<string>;
}

export interface ConnectorCatalogServerInput {
  readonly connectorId: string;
  readonly serverName: string;
  readonly displayName?: string;
  readonly tools: ReadonlyArray<McpToolDefinition>;
}

function toCamelIdentifier(raw: string): string {
  const cleaned = raw
    .trim()
    .replace(/^[^A-Za-z0-9]+|[^A-Za-z0-9]+$/g, "")
    .split(/[^A-Za-z0-9]+/)
    .filter((part) => part.length > 0);
  if (cleaned.length === 0) return "callTool";
  const [first, ...rest] = cleaned;
  const joined =
    first!.toLowerCase() +
    rest.map((part) => part.slice(0, 1).toUpperCase() + part.slice(1).toLowerCase()).join("");
  return /^[0-9]/.test(joined) ? `_${joined}` : joined;
}

function toNamespaceSlug(raw: string): string {
  const slug = raw
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9_]+/g, "_")
    .replace(/^_+|_+$/g, "");
  if (!slug) return "server";
  return /^[0-9]/.test(slug) ? `_${slug}` : slug;
}

export function connectorNamespaceAliases(serverName: string): {
  readonly primary: string;
  readonly aliases: ReadonlyArray<string>;
} {
  const normalized = toNamespaceSlug(serverName);
  const strippedConnector = normalized.replace(/_connector$/, "");
  const strippedHub = normalized.replace(/_hub$/, "");
  if (normalized.endsWith("_connector") && strippedConnector.length > 0) {
    return { primary: strippedConnector, aliases: [strippedConnector, normalized] };
  }
  if (normalized.endsWith("_hub") && strippedHub.length > 0) {
    return { primary: normalized, aliases: [normalized, strippedHub] };
  }
  return { primary: normalized, aliases: [normalized] };
}

function classifySaintTool(toolName: string): {
  readonly namespace: string;
  readonly rawMethod: string;
} {
  if (toolName.startsWith("saint_lsp_")) {
    return { namespace: "lsp", rawMethod: toolName.slice("saint_lsp_".length) };
  }
  if (FAST_CODE_TOOLS.has(toolName)) {
    const stripped = toolName.startsWith("saint_code_")
      ? toolName.slice("saint_code_".length)
      : toolName.replace(/^saint_/, "");
    return { namespace: "code", rawMethod: stripped };
  }
  if (toolName.startsWith("computer_")) {
    return { namespace: "computer", rawMethod: toolName.slice("computer_".length) };
  }
  const group = saintToolGroupFor(toolName);
  switch (group) {
    case "browser":
      return { namespace: "browser", rawMethod: toolName.replace(/^browser_/, "") };
    case "device":
      return { namespace: "device", rawMethod: toolName.replace(/^device_/, "") };
    case "debug":
      return { namespace: "debug", rawMethod: toolName.replace(/^saint_debug_/, "") };
    case "diagnostics":
      return { namespace: "diagnostics", rawMethod: toolName.replace(/^saint_/, "") };
    case "hub":
      return {
        namespace: "hub",
        rawMethod: toolName.startsWith("saint_hub_")
          ? toolName.slice("saint_hub_".length)
          : toolName.replace(/^saint_/, ""),
      };
    case "kanban":
      return { namespace: "kanban", rawMethod: toolName.replace(/^saint_/, "") };
    case "todo":
      return { namespace: "todos", rawMethod: toolName.replace(/^saint_/, "") };
    case "automation":
      return { namespace: "automations", rawMethod: toolName.replace(/^saint_/, "") };
    case "flow":
      return {
        namespace: "flow",
        rawMethod: toolName.startsWith("saint_flow_")
          ? toolName.slice("saint_flow_".length)
          : toolName.replace(/^saint_/, ""),
      };
    case "visual":
      return { namespace: "visual", rawMethod: "show" };
    case "e2e":
      return { namespace: "e2e", rawMethod: "review" };
    default: {
      if (toolName.includes("automation")) {
        return { namespace: "automations", rawMethod: toolName.replace(/^saint_/, "") };
      }
      return { namespace: "threads", rawMethod: toolName.replace(/^saint_/, "") };
    }
  }
}

function uniqueMethodName(base: string, taken: Set<string>): string {
  const reserved = base === "call" ? "callTool" : base;
  if (!taken.has(reserved)) {
    taken.add(reserved);
    return reserved;
  }
  let suffix = 2;
  while (taken.has(`${reserved}${suffix}`)) {
    suffix += 1;
  }
  const resolved = `${reserved}${suffix}`;
  taken.add(resolved);
  return resolved;
}

export function buildSaintSdkEntries(
  definitions: ReadonlyArray<McpToolDefinition>,
): ReadonlyArray<CodeModeSdkEntry> {
  const takenByNamespace = new Map<string, Set<string>>();
  const entries: CodeModeSdkEntry[] = [];

  for (const definition of definitions) {
    if (EXCLUDED_META_TOOLS.has(definition.name)) continue;
    const { namespace, rawMethod } = classifySaintTool(definition.name);
    let taken = takenByNamespace.get(namespace);
    if (!taken) {
      taken = new Set<string>();
      takenByNamespace.set(namespace, taken);
    }
    const methodName = uniqueMethodName(toCamelIdentifier(rawMethod), taken);
    const readOnly = definition.annotations?.readOnlyHint === true;
    const destructive = definition.annotations?.destructiveHint === true;
    entries.push({
      root: "saint",
      namespace,
      namespaceAliases: [namespace],
      methodName,
      sdkPath: `api.saint.${namespace}.${methodName}`,
      mcpToolName: definition.name,
      description: definition.description,
      inputSchema: definition.inputSchema,
      readOnly,
      destructive,
      omitTopLevelProperties: SAINT_OMITTED_TOP_LEVEL_PROPS,
    });
  }

  return entries;
}

export function buildConnectorSdkEntries(
  servers: ReadonlyArray<ConnectorCatalogServerInput>,
): ReadonlyArray<CodeModeSdkEntry> {
  const entries: CodeModeSdkEntry[] = [];
  const usedPrimaryNamespaces = new Set<string>();

  for (const server of servers) {
    const aliasInfo = connectorNamespaceAliases(server.serverName);
    let primary = aliasInfo.primary;
    if (usedPrimaryNamespaces.has(primary)) {
      primary = toNamespaceSlug(server.serverName);
    }
    usedPrimaryNamespaces.add(primary);
    const aliases = [...new Set([primary, ...aliasInfo.aliases])];
    const taken = new Set<string>();

    for (const tool of server.tools) {
      const methodName = uniqueMethodName(toCamelIdentifier(tool.name), taken);
      const readOnly =
        tool.annotations?.readOnlyHint === true && tool.annotations?.destructiveHint !== true;
      const destructive = tool.annotations?.destructiveHint === true;
      entries.push({
        root: "connectors",
        namespace: primary,
        namespaceAliases: aliases,
        methodName,
        sdkPath: `api.connectors.${primary}.${methodName}`,
        mcpToolName: tool.name,
        connectorId: server.connectorId,
        serverName: server.serverName,
        description: tool.description,
        inputSchema: tool.inputSchema,
        readOnly,
        destructive,
      });
    }
  }

  return entries;
}

const NAMESPACE_SUMMARIES: Readonly<Record<string, string>> = {
  "saint.threads": "Projects, threads, messages, delegation, wait, and thread metadata.",
  "saint.diagnostics": "Thread activity, durable events, runtime events, and forensic diagnosis.",
  "saint.code": "Fast workspace repo map, code read/search, line/symbol/JSON patching, and checks.",
  "saint.lsp":
    "Warm TypeScript/JavaScript diagnostics, definitions, references, symbols, refactor.",
  "saint.hub": "Hub and project coordination: overview, tasks, documents, memory, library.",
  "saint.kanban": "Kanban board cards: list, create, move, edit, delete.",
  "saint.todos": "User Tasks / to-do list items.",
  "saint.automations": "Saint scheduled and event-driven automations and run reporting.",
  "saint.flow": "Multi-step flows, fork-continue, SAP coordination, and Ledger handle reader.",
  "saint.browser": "Saint integrated browser automation (open, navigate, script, screenshot).",
  "saint.device": "iOS Simulator control.",
  "saint.computer": "Desktop computer control.",
  "saint.debug": "Live JavaScript/TypeScript DAP debugging sessions.",
  "saint.visual": "Inline visual charts, tables, comparisons, and interactive HTML blocks.",
  "saint.e2e": "End-to-end review workflow (explicit E2E requests only).",
};

export interface SaintApiSearchOptions {
  readonly query?: string | undefined;
  readonly namespace?: string | undefined;
  readonly detail?: "signatures" | "full" | undefined;
  readonly limit?: number | undefined;
}

function normalizeNamespaceFilter(raw: string): string {
  return raw
    .trim()
    .toLowerCase()
    .replace(/^api\./, "");
}

function matchesNamespaceFilter(entry: CodeModeSdkEntry, normalizedFilter: string): boolean {
  const fullPrimary = `${entry.root}.${entry.namespace}`.toLowerCase();
  if (fullPrimary === normalizedFilter || fullPrimary.startsWith(`${normalizedFilter}.`)) {
    return true;
  }
  if (entry.root.toLowerCase() === normalizedFilter) {
    return true;
  }
  if (entry.namespace.toLowerCase() === normalizedFilter) {
    return true;
  }
  return entry.namespaceAliases.some(
    (alias) =>
      alias.toLowerCase() === normalizedFilter ||
      `${entry.root}.${alias}`.toLowerCase() === normalizedFilter,
  );
}

function scoreEntry(
  entry: CodeModeSdkEntry,
  tokens: ReadonlyArray<string>,
  rawQuery: string,
): number {
  if (tokens.length === 0) return 1;
  const sdkLower = entry.sdkPath.toLowerCase();
  const methodLower = entry.methodName.toLowerCase();
  const mcpLower = entry.mcpToolName.toLowerCase();
  const nsLower = `${entry.root}.${entry.namespace}`.toLowerCase();
  const descLower = entry.description.toLowerCase();
  const propNames =
    entry.inputSchema.properties && typeof entry.inputSchema.properties === "object"
      ? Object.keys(entry.inputSchema.properties as Record<string, unknown>)
          .join(" ")
          .toLowerCase()
      : "";

  let score = 0;
  if (mcpLower === rawQuery || sdkLower.endsWith(`.${rawQuery}`)) {
    score += 120;
  }
  for (const token of tokens) {
    let tokenScore = 0;
    if (methodLower === token || mcpLower === token) tokenScore += 40;
    else if (methodLower.includes(token) || mcpLower.includes(token)) tokenScore += 24;
    if (
      nsLower.includes(token) ||
      entry.namespaceAliases.some((a) => a.toLowerCase().includes(token))
    ) {
      tokenScore += 18;
    }
    if (propNames.includes(token)) tokenScore += 10;
    if (descLower.includes(token)) tokenScore += 8;
    score += tokenScore;
  }
  return score;
}

export function searchCodeModeCatalog(
  entries: ReadonlyArray<CodeModeSdkEntry>,
  options: SaintApiSearchOptions = {},
): Record<string, unknown> {
  const rawQuery = options.query?.trim().toLowerCase() ?? "";
  const nsFilter = options.namespace?.trim() ? normalizeNamespaceFilter(options.namespace) : "";
  const detail = options.detail === "full" ? "full" : "signatures";
  const limit = Math.min(40, Math.max(1, Math.trunc(options.limit ?? 25)));

  if (!rawQuery && !nsFilter) {
    const grouped = new Map<
      string,
      {
        root: string;
        namespace: string;
        methods: string[];
        readOnlyCount: number;
        serverName?: string;
      }
    >();
    for (const entry of entries) {
      const key = `${entry.root}.${entry.namespace}`;
      let bucket = grouped.get(key);
      if (!bucket) {
        bucket = {
          root: entry.root,
          namespace: entry.namespace,
          methods: [],
          readOnlyCount: 0,
          ...(entry.serverName ? { serverName: entry.serverName } : {}),
        };
        grouped.set(key, bucket);
      }
      bucket.methods.push(entry.methodName);
      if (entry.readOnly) bucket.readOnlyCount += 1;
    }

    return {
      mode: "directory",
      totalMethods: entries.length,
      namespaces: [...grouped.entries()].map(([key, bucket]) => ({
        namespace: key,
        summary:
          NAMESPACE_SUMMARIES[key] ??
          (bucket.serverName
            ? `Connected MCP server (${bucket.serverName}).`
            : `${bucket.root} ${bucket.namespace} methods.`),
        methodCount: bucket.methods.length,
        sampleMethods: bucket.methods.slice(0, 6),
      })),
      usage:
        "Pass { query } or { namespace } to inspect TypeScript signatures, then run composed async JS/TS in one turn via saint_api_execute({ code }).",
    };
  }

  const tokens = rawQuery
    .split(/[^a-z0-9_]+/)
    .map((token) => token.trim())
    .filter((token) => token.length > 0);

  const scored = entries
    .filter((entry) => (!nsFilter ? true : matchesNamespaceFilter(entry, nsFilter)))
    .map((entry) => ({ entry, score: scoreEntry(entry, tokens, rawQuery) }))
    .filter((item) => item.score > 0)
    .sort((left, right) =>
      right.score !== left.score
        ? right.score - left.score
        : left.entry.sdkPath.localeCompare(right.entry.sdkPath),
    );

  const page = scored.slice(0, limit);
  const declarations = page
    .map(({ entry }) =>
      renderSdkMethodDeclaration({
        sdkPath: entry.sdkPath,
        mcpToolName: entry.mcpToolName,
        description: entry.description,
        inputSchema: entry.inputSchema,
        readOnly: entry.readOnly,
        destructive: entry.destructive,
        detail,
        ...(entry.omitTopLevelProperties
          ? { omitTopLevelProperties: entry.omitTopLevelProperties }
          : {}),
      }),
    )
    .join("\n\n");

  return {
    mode: "results",
    count: page.length,
    totalMatches: scored.length,
    truncated: scored.length > page.length,
    declarations,
    escapeHatches: [
      "api.saint.call(mcpToolName, args)",
      ...(entries.some((e) => e.root === "connectors")
        ? ["api.connectors.call(serverNameOrAlias, mcpToolName, args)"]
        : []),
    ],
  };
}

export function resolveCodeModeEntry(
  entries: ReadonlyArray<CodeModeSdkEntry>,
  root: "saint" | "connectors",
  namespace: string,
  method: string,
): CodeModeSdkEntry | null {
  if (root === "saint" && namespace === "__call__") {
    return (
      entries.find(
        (entry) =>
          entry.root === "saint" && (entry.mcpToolName === method || entry.methodName === method),
      ) ?? null
    );
  }

  const nsLower = namespace.toLowerCase();
  const candidates = entries.filter(
    (entry) =>
      entry.root === root &&
      (entry.namespace.toLowerCase() === nsLower ||
        entry.namespaceAliases.some((alias) => alias.toLowerCase() === nsLower) ||
        entry.serverName?.toLowerCase() === nsLower),
  );

  if (candidates.length === 0) return null;

  return (
    candidates.find((entry) => entry.methodName === method) ??
    candidates.find((entry) => entry.mcpToolName === method) ??
    candidates.find((entry) => entry.methodName.toLowerCase() === method.toLowerCase()) ??
    candidates.find((entry) => entry.mcpToolName.toLowerCase() === method.toLowerCase()) ??
    null
  );
}

export function suggestMethodsInNamespace(
  entries: ReadonlyArray<CodeModeSdkEntry>,
  root: "saint" | "connectors",
  namespace: string,
): ReadonlyArray<string> {
  const nsLower = namespace.toLowerCase();
  return entries
    .filter(
      (entry) =>
        entry.root === root &&
        (entry.namespace.toLowerCase() === nsLower ||
          entry.namespaceAliases.some((alias) => alias.toLowerCase() === nsLower) ||
          entry.serverName?.toLowerCase() === nsLower),
    )
    .slice(0, 10)
    .map((entry) => entry.methodName);
}

function renderCompactMethodCall(entry: CodeModeSdkEntry): string {
  const props =
    entry.inputSchema.properties && typeof entry.inputSchema.properties === "object"
      ? (entry.inputSchema.properties as Record<string, unknown>)
      : {};
  const required = new Set(
    Array.isArray(entry.inputSchema.required)
      ? entry.inputSchema.required.filter((item): item is string => typeof item === "string")
      : [],
  );
  const keys = Object.keys(props).filter((key) => !entry.omitTopLevelProperties?.has(key));
  if (keys.length === 0) {
    return `${entry.methodName}()`;
  }
  // Always list required parameters first so compact truncation never hides a
  // required argument from Turn-1 callers.
  const orderedKeys = [
    ...keys.filter((key) => required.has(key)),
    ...keys.filter((key) => !required.has(key)),
  ];
  const visibleLimit = Math.max(6, orderedKeys.filter((key) => required.has(key)).length);
  const params = orderedKeys
    .slice(0, visibleLimit)
    .map((key) => (required.has(key) ? key : `${key}?`));
  const suffix = orderedKeys.length > visibleLimit ? ",..." : "";
  return `${entry.methodName}({${params.join(",")}${suffix}})`;
}

/**
 * Renders an ultra-compact 1-line-per-namespace API cheat sheet (`~150–500` tokens)
 * embedded into `saint_api_execute`'s description so models can execute common
 * queries on Turn 1 without burning a separate `saint_api_search` round-trip.
 */
export function renderCompactApiIndex(
  entries: ReadonlyArray<CodeModeSdkEntry>,
  options: { readonly maxChars?: number | undefined } = {},
): string {
  const maxChars = options.maxChars ?? 2_400;
  if (entries.length === 0) return "";

  const grouped = new Map<string, CodeModeSdkEntry[]>();
  for (const entry of entries) {
    const key = `api.${entry.root}.${entry.namespace}`;
    const bucket = grouped.get(key);
    if (bucket) {
      bucket.push(entry);
    } else {
      grouped.set(key, [entry]);
    }
  }

  const lines: string[] = [];
  let usedChars = 0;
  let omittedNamespaces = 0;

  for (const [nsKey, bucket] of grouped) {
    const methods = bucket.map(renderCompactMethodCall).join(", ");
    const line = `- ${nsKey}: ${methods}`;
    if (usedChars + line.length + 1 > maxChars) {
      omittedNamespaces += 1;
      continue;
    }
    lines.push(line);
    usedChars += line.length + 1;
  }

  if (omittedNamespaces > 0) {
    lines.push(`- (+${omittedNamespaces} more namespaces: call saint_api_search)`);
  }

  return lines.join("\n");
}
