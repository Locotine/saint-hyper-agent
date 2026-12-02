// FILE: ContextMonitor.logic.ts
// Purpose: Pure view-model derivation for the thread & nested-session Context Monitor:
//          merges live provider context inspection (e.g. Claude `getContextUsage({ detail: "full" })`)
//          with persisted `ContextWindowSnapshot` telemetry, computes segmented bar widths,
//          category breakdown rows, deferred tool summaries, and nested-session rollups.
// Layer: Chat UI logic
// Exports: deriveContextMonitorViewModel, formatContextMonitorTokens, ContextMonitorViewModel

import type {
  ContextUsageCategory,
  ProviderGetContextUsageResult,
  ProviderKind,
  ThreadId,
} from "@saint/contracts";
import type { ContextWindowSnapshot } from "~/lib/contextWindow";
import type { SubagentStatusKind } from "~/lib/subagentPresentation";

export type ContextMonitorDrilldownKey =
  | "mcpTools"
  | "agents"
  | "skills"
  | "memoryFiles"
  | "systemTools"
  | "systemPrompt"
  | "messages";

export interface ContextMonitorRow {
  readonly id: string;
  readonly name: string;
  readonly tokens: number;
  readonly tokenLabel: string;
  readonly percentLabel: string;
  readonly percentOfWindow: number;
  readonly color: string;
  readonly kind: "used" | "buffer" | "free" | "deferred";
  readonly drilldownKey?: ContextMonitorDrilldownKey;
}

export interface ContextMonitorBarSegment {
  readonly id: string;
  readonly name: string;
  readonly widthPercent: number;
  readonly color: string;
  readonly kind: "used" | "buffer";
}

export interface NestedSessionContextSummary {
  readonly threadId: ThreadId;
  readonly label: string;
  readonly role: string | null;
  readonly modelLabel: string | null;
  readonly statusKind: SubagentStatusKind | null;
  readonly usage: ContextWindowSnapshot | null;
  readonly totalTokensFallback: number | null;
}

export interface ContextMonitorViewModel {
  readonly hasUsage: boolean;
  readonly usedTokens: number;
  readonly maxTokens: number | null;
  readonly rawMaxTokens: number | null;
  readonly autoCompactThreshold: number | null;
  readonly usedPercent: number | null;
  readonly usedPercentLabel: string | null;
  readonly ratioLabel: string;
  readonly barSegments: ReadonlyArray<ContextMonitorBarSegment>;
  readonly usedRows: ReadonlyArray<ContextMonitorRow>;
  readonly reserveAndDeferredRows: ReadonlyArray<ContextMonitorRow>;
  readonly mcpTools: ProviderGetContextUsageResult["mcpTools"];
  readonly agents: ProviderGetContextUsageResult["agents"];
  readonly skills: ProviderGetContextUsageResult["skills"] | null;
  readonly memoryFiles: ProviderGetContextUsageResult["memoryFiles"];
  readonly systemTools: ProviderGetContextUsageResult["systemTools"];
  readonly systemPromptSections: ProviderGetContextUsageResult["systemPromptSections"];
  readonly deferredBuiltinTools: ProviderGetContextUsageResult["deferredBuiltinTools"];
  readonly messageBreakdown: ProviderGetContextUsageResult["messageBreakdown"] | null;
  readonly mcpToolCount: number;
  readonly customAgentCount: number;
  readonly skillCount: number;
  readonly memoryFileCount: number;
  readonly isLiveBreakdown: boolean;
  readonly isAutoCompactEnabled: boolean;
}

const COLOR_MESSAGES = "#3b82f6";
const COLOR_SYSTEM_TOOLS = "#f97316";
const COLOR_MCP_TOOLS = "#10b981";
const COLOR_SYSTEM_PROMPT = "#eab308";
const COLOR_SECONDARY_USED = "#a1a1aa";
const COLOR_BUFFER = "#52525b";
const COLOR_FREE = "#3f3f46";
const COLOR_DEFERRED = "#71717a";

/** Formats token counts using compact uppercase units matching the Context Monitor UI
 *  (`142`, `3.6K`, `37.6K`, `33K`, `862.4K`, `1M`). */
export function formatContextMonitorTokens(tokens: number): string {
  const safe = Number.isFinite(tokens) ? Math.max(0, Math.round(tokens)) : 0;
  if (safe < 1_000) {
    return String(safe);
  }
  if (safe < 1_000_000) {
    const k = safe / 1_000;
    const rounded = k >= 100 ? Math.round(k * 10) / 10 : Math.round(k * 10) / 10;
    const formatted = Number.isInteger(rounded) ? String(rounded) : rounded.toFixed(1);
    if (rounded >= 1_000) {
      return "1M";
    }
    return `${formatted}K`;
  }
  const m = safe / 1_000_000;
  const rounded = Math.round(m * 10) / 10;
  const formatted = Number.isInteger(rounded) ? String(rounded) : rounded.toFixed(1);
  return `${formatted}M`;
}

function formatCategoryPercent(
  tokens: number,
  denominator: number | null,
): {
  percent: number;
  label: string;
} {
  if (denominator === null || denominator <= 0) {
    return { percent: 0, label: "—" };
  }
  const percent = Math.max(0, Math.min(100, (tokens / denominator) * 100));
  return { percent, label: `${percent.toFixed(1)}%` };
}

function formatHeaderPercent(percent: number | null): string | null {
  if (percent === null || !Number.isFinite(percent)) {
    return null;
  }
  const clamped = Math.max(0, Math.min(100, percent));
  if (clamped > 0 && clamped < 10) {
    const oneDecimal = Math.round(clamped * 10) / 10;
    return Number.isInteger(oneDecimal) ? `${oneDecimal}% used` : `${oneDecimal.toFixed(1)}% used`;
  }
  return `${Math.round(clamped)}% used`;
}

function resolveCategoryKind(
  category: ContextUsageCategory,
): "used" | "buffer" | "free" | "deferred" {
  if (category.kind) {
    return category.kind;
  }
  if (category.isDeferred) {
    return "deferred";
  }
  const normalized = category.name.trim().toLowerCase();
  if (normalized.includes("deferred")) return "deferred";
  if (normalized.includes("free")) return "free";
  if (normalized.includes("buffer") || normalized.includes("autocompact")) return "buffer";
  return "used";
}

function resolveCategoryColor(
  name: string,
  kind: "used" | "buffer" | "free" | "deferred",
  sdkColor?: string,
): string {
  if (kind === "free") return COLOR_FREE;
  if (kind === "buffer") return COLOR_BUFFER;
  if (kind === "deferred") return COLOR_DEFERRED;
  const normalized = name.trim().toLowerCase();
  if (normalized === "messages" || normalized === "fresh input") return COLOR_MESSAGES;
  if (normalized === "system tools" || normalized === "output") return COLOR_SYSTEM_TOOLS;
  if (normalized === "mcp tools" || normalized === "cached input") return COLOR_MCP_TOOLS;
  if (normalized === "system prompt" || normalized === "reasoning") return COLOR_SYSTEM_PROMPT;
  if (
    normalized === "skills" ||
    normalized === "custom agents" ||
    normalized === "mcp server instructions" ||
    normalized === "memory files"
  ) {
    return COLOR_SECONDARY_USED;
  }
  if (sdkColor) {
    const c = sdkColor.trim().toLowerCase();
    if (c.startsWith("#") || c.startsWith("rgb") || c.startsWith("hsl")) {
      return sdkColor;
    }
    if (c.includes("blue") || c.includes("cyan")) return COLOR_MESSAGES;
    if (c.includes("orange") || c.includes("red")) return COLOR_SYSTEM_TOOLS;
    if (c.includes("green") || c.includes("emerald") || c.includes("teal")) return COLOR_MCP_TOOLS;
    if (c.includes("yellow") || c.includes("amber")) return COLOR_SYSTEM_PROMPT;
  }
  return COLOR_SECONDARY_USED;
}

function resolveDrilldownKey(
  name: string,
  kind: "used" | "buffer" | "free" | "deferred",
): ContextMonitorDrilldownKey | undefined {
  if (kind !== "used" && kind !== "deferred") {
    return undefined;
  }
  const normalized = name.trim().toLowerCase();
  if (normalized.startsWith("mcp tools")) return "mcpTools";
  if (normalized.includes("custom agent") || normalized === "agents") return "agents";
  if (normalized === "skills") return "skills";
  if (normalized.includes("memory")) return "memoryFiles";
  if (normalized.startsWith("system tools")) return "systemTools";
  if (normalized === "system prompt" || normalized === "mcp server instructions") {
    return "systemPrompt";
  }
  if (normalized === "messages") return "messages";
  return undefined;
}

function buildFallbackRows(
  usage: ContextWindowSnapshot,
  denominator: number | null,
): {
  usedRows: ContextMonitorRow[];
  reserveAndDeferredRows: ContextMonitorRow[];
} {
  const usedRows: ContextMonitorRow[] = [];
  const inputTokens = usage.lastInputTokens ?? usage.inputTokens ?? null;
  const cachedTokens = usage.lastCachedInputTokens ?? usage.cachedInputTokens ?? null;
  const outputTokens = usage.lastOutputTokens ?? usage.outputTokens ?? null;
  const reasoningTokens = usage.lastReasoningOutputTokens ?? usage.reasoningOutputTokens ?? null;

  const pushUsed = (id: string, name: string, tokens: number, color: string) => {
    if (tokens <= 0) return;
    const pct = formatCategoryPercent(tokens, denominator);
    usedRows.push({
      id,
      name,
      tokens,
      tokenLabel: formatContextMonitorTokens(tokens),
      percentLabel: pct.label,
      percentOfWindow: pct.percent,
      color,
      kind: "used",
    });
  };

  const hasSplit =
    (inputTokens !== null && inputTokens > 0) ||
    (cachedTokens !== null && cachedTokens > 0) ||
    (outputTokens !== null && outputTokens > 0) ||
    (reasoningTokens !== null && reasoningTokens > 0);

  if (hasSplit) {
    const freshInput =
      inputTokens !== null
        ? Math.max(
            0,
            inputTokens - (cachedTokens !== null ? Math.min(inputTokens, cachedTokens) : 0),
          )
        : 0;
    const visibleOutput =
      outputTokens !== null
        ? Math.max(
            0,
            outputTokens - (reasoningTokens !== null ? Math.min(outputTokens, reasoningTokens) : 0),
          )
        : 0;
    pushUsed("fresh-input", "Fresh input", freshInput, COLOR_MESSAGES);
    pushUsed("cached-input", "Cached input", cachedTokens ?? 0, COLOR_MCP_TOOLS);
    pushUsed("output", "Output", visibleOutput, COLOR_SYSTEM_TOOLS);
    pushUsed("reasoning", "Reasoning", reasoningTokens ?? 0, COLOR_SYSTEM_PROMPT);
  }

  if (usedRows.length === 0 && usage.usedTokens > 0) {
    pushUsed("messages", "Messages", usage.usedTokens, COLOR_MESSAGES);
  }

  const reserveAndDeferredRows: ContextMonitorRow[] = [];
  if (denominator !== null && denominator > 0) {
    const freeTokens = Math.max(0, Math.round(denominator - usage.usedTokens));
    const pct = formatCategoryPercent(freeTokens, denominator);
    reserveAndDeferredRows.push({
      id: "free-space",
      name: "Free space",
      tokens: freeTokens,
      tokenLabel: formatContextMonitorTokens(freeTokens),
      percentLabel: pct.label,
      percentOfWindow: pct.percent,
      color: COLOR_FREE,
      kind: "free",
    });
  }

  return { usedRows, reserveAndDeferredRows };
}

export function deriveContextMonitorViewModel(input: {
  readonly usage: ContextWindowSnapshot | null;
  readonly liveInspection?: ProviderGetContextUsageResult | null;
  readonly provider?: ProviderKind | null;
}): ContextMonitorViewModel {
  const { usage, liveInspection } = input;
  const live = liveInspection?.live === true ? liveInspection : null;

  const rawCategories: ReadonlyArray<ContextUsageCategory> =
    live && live.categories.length > 0 ? live.categories : (usage?.contextCategories ?? []);

  const usedTokens = live?.totalTokens ?? usage?.usedTokens ?? 0;
  const rawMaxTokens = live?.rawMaxTokens ?? usage?.rawMaxTokens ?? null;
  const autoCompactThreshold = live?.autoCompactThreshold ?? usage?.autoCompactThreshold ?? null;
  // When raw categories include an explicit "Autocompact buffer" + "Free space", their
  // percentages are relative to rawMaxTokens (e.g. 1M in Claude's Context panel).
  const hasExplicitBuffer = rawCategories.some(
    (category) => resolveCategoryKind(category) === "buffer",
  );
  const displayMaxTokens =
    hasExplicitBuffer && rawMaxTokens !== null && rawMaxTokens > 0
      ? rawMaxTokens
      : (live?.maxTokens ?? usage?.maxTokens ?? rawMaxTokens ?? null);

  const hasUsage =
    live !== null ||
    (usage !== null &&
      (usage.usedTokens > 0 ||
        (usage.maxTokens != null && usage.maxTokens > 0) ||
        usage.usedPercentage !== null));

  const computedPercent =
    live?.percentage !== undefined
      ? Math.max(0, Math.min(100, live.percentage))
      : displayMaxTokens !== null && displayMaxTokens > 0
        ? Math.max(0, Math.min(100, (usedTokens / displayMaxTokens) * 100))
        : (usage?.usedPercentage ?? null);

  const ratioLabel =
    displayMaxTokens !== null && displayMaxTokens > 0
      ? `${formatContextMonitorTokens(usedTokens)} / ${formatContextMonitorTokens(displayMaxTokens)}`
      : formatContextMonitorTokens(usedTokens);

  let usedRows: ContextMonitorRow[];
  let reserveAndDeferredRows: ContextMonitorRow[];

  if (rawCategories.length > 0) {
    usedRows = [];
    reserveAndDeferredRows = [];
    rawCategories.forEach((category, index) => {
      const kind = resolveCategoryKind(category);
      const color = resolveCategoryColor(category.name, kind, category.color);
      const drilldownKey = resolveDrilldownKey(category.name, kind);
      const pct =
        kind === "deferred"
          ? { percent: 0, label: "—" }
          : formatCategoryPercent(category.tokens, displayMaxTokens);
      const row: ContextMonitorRow = {
        id: `${kind}-${index}-${category.name}`,
        name: category.name,
        tokens: category.tokens,
        tokenLabel: formatContextMonitorTokens(category.tokens),
        percentLabel: pct.label,
        percentOfWindow: pct.percent,
        color,
        kind,
        ...(drilldownKey ? { drilldownKey } : {}),
      };
      if (kind === "used") {
        usedRows.push(row);
      } else {
        reserveAndDeferredRows.push(row);
      }
    });
  } else if (usage) {
    const fallback = buildFallbackRows(usage, displayMaxTokens);
    usedRows = fallback.usedRows;
    reserveAndDeferredRows = fallback.reserveAndDeferredRows;
  } else {
    usedRows = [];
    reserveAndDeferredRows = [];
  }

  // Build proportional bar segments (used categories + autocompact buffer).
  const barSegments: ContextMonitorBarSegment[] = [];
  if (displayMaxTokens !== null && displayMaxTokens > 0) {
    let accumulatedPercent = 0;
    const candidates = [
      ...usedRows,
      ...reserveAndDeferredRows.filter((row) => row.kind === "buffer"),
    ];
    for (const row of candidates) {
      if (row.tokens <= 0 || accumulatedPercent >= 100) continue;
      const rawWidth = (row.tokens / displayMaxTokens) * 100;
      const widthPercent = Math.min(100 - accumulatedPercent, Math.max(0.4, rawWidth));
      accumulatedPercent += widthPercent;
      barSegments.push({
        id: row.id,
        name: row.name,
        widthPercent,
        color: row.color,
        kind: row.kind === "buffer" ? "buffer" : "used",
      });
    }
  } else if (computedPercent !== null && computedPercent > 0) {
    barSegments.push({
      id: "used",
      name: "Context used",
      widthPercent: Math.max(1, Math.min(100, computedPercent)),
      color: COLOR_MESSAGES,
      kind: "used",
    });
  }

  const mcpTools = [...(live?.mcpTools ?? [])].toSorted((a, b) => b.tokens - a.tokens);
  const agents = [...(live?.agents ?? [])].toSorted((a, b) => b.tokens - a.tokens);
  const memoryFiles = [...(live?.memoryFiles ?? [])].toSorted((a, b) => b.tokens - a.tokens);
  const systemTools = [...(live?.systemTools ?? [])].toSorted((a, b) => b.tokens - a.tokens);
  const systemPromptSections = [...(live?.systemPromptSections ?? [])].toSorted(
    (a, b) => b.tokens - a.tokens,
  );
  const deferredBuiltinTools = [...(live?.deferredBuiltinTools ?? [])].toSorted(
    (a, b) => b.tokens - a.tokens,
  );
  const skills = live?.skills
    ? {
        ...live.skills,
        skillFrontmatter: [...live.skills.skillFrontmatter].toSorted((a, b) => b.tokens - a.tokens),
      }
    : null;

  return {
    hasUsage,
    usedTokens,
    maxTokens: displayMaxTokens,
    rawMaxTokens,
    autoCompactThreshold,
    usedPercent: computedPercent,
    usedPercentLabel: formatHeaderPercent(computedPercent),
    ratioLabel,
    barSegments,
    usedRows,
    reserveAndDeferredRows,
    mcpTools,
    agents,
    skills,
    memoryFiles,
    systemTools,
    systemPromptSections,
    deferredBuiltinTools,
    messageBreakdown: live?.messageBreakdown ?? null,
    mcpToolCount: live ? live.mcpTools.length : (usage?.mcpToolCount ?? 0),
    customAgentCount: live ? live.agents.length : (usage?.customAgentCount ?? 0),
    skillCount: live?.skills ? live.skills.totalSkills : (usage?.skillCount ?? 0),
    memoryFileCount: live ? live.memoryFiles.length : (usage?.memoryFileCount ?? 0),
    isLiveBreakdown: live !== null,
    isAutoCompactEnabled: live?.isAutoCompactEnabled ?? usage?.compactsAutomatically ?? false,
  };
}
