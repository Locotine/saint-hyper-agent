import type {
  ModelUsage,
  NonNullableUsage,
  SDKControlGetContextUsageResponse,
} from "@anthropic-ai/claude-agent-sdk";
import type {
  ContextUsageCategory,
  ProviderGetContextUsageResult,
  ThreadTokenUsageSnapshot,
} from "@saint/contracts";
import {
  getClaudeContextWindowSuffix,
  getDefaultAutoCompactWindow,
  getModelCapabilities,
  hasAutoCompactWindowOption,
  stripClaudeContextWindowSuffix,
  trimOrNull,
} from "@saint/shared/model";

import { positiveFiniteNumber } from "./tokenUsage.ts";

export const CLAUDE_CONTEXT_WINDOW_MAX_TOKENS = {
  "200k": 200_000,
  "1m": 1_000_000,
} as const;

function claudeContextWindowTokensForOption(value: string | null): number | undefined {
  return value !== null && Object.hasOwn(CLAUDE_CONTEXT_WINDOW_MAX_TOKENS, value)
    ? CLAUDE_CONTEXT_WINDOW_MAX_TOKENS[value as keyof typeof CLAUDE_CONTEXT_WINDOW_MAX_TOKENS]
    : undefined;
}

const CLAUDE_DEFAULT_CONTEXT_WINDOW_TOKENS = 200_000;
const CLAUDE_CONTEXT_WARNING_RATIO = 0.8;
const CLAUDE_UNCACHED_INGESTION_WARNING_TOKENS = 50_000;

export type ClaudeContextUsageWarningKey = "uncached-ingestion" | "near-window" | "large-prompt";

export interface ClaudeContextUsageWarning {
  readonly key: ClaudeContextUsageWarningKey;
  readonly message: string;
}

export interface ClaudeContextUsageWarningDecisions {
  readonly first: ClaudeContextUsageWarning;
  readonly second?: ClaudeContextUsageWarning;
}

export function maxClaudeContextWindowFromModelUsage(
  modelUsage: Record<string, ModelUsage> | undefined,
): number | undefined {
  if (!modelUsage) return undefined;

  let maxContextWindow: number | undefined;
  for (const value of Object.values(modelUsage)) {
    const contextWindow = positiveFiniteNumber(value.contextWindow);
    if (contextWindow === undefined) {
      continue;
    }
    maxContextWindow = Math.max(maxContextWindow ?? 0, contextWindow);
  }

  return maxContextWindow;
}

function finiteClaudeTokenCountOrZero(value: unknown): number {
  return typeof value === "number" && Number.isFinite(value) ? value : 0;
}

export function claudePromptTokensFromRawUsage(usage: Record<string, unknown>): number {
  return (
    finiteClaudeTokenCountOrZero(usage.input_tokens) +
    finiteClaudeTokenCountOrZero(usage.cache_creation_input_tokens) +
    finiteClaudeTokenCountOrZero(usage.cache_read_input_tokens)
  );
}

function formatApproxTokens(tokens: number): string {
  return tokens >= 1_000 ? `~${Math.round(tokens / 1_000)}k` : String(Math.round(tokens));
}

export function resolveClaudeEffectiveContextBudget(
  lastKnownAutoCompactThreshold: number | undefined,
  currentAutoCompactWindow: number | undefined,
  lastKnownContextWindow: number | undefined,
): number | undefined {
  const autoCompactBudget = lastKnownAutoCompactThreshold ?? currentAutoCompactWindow;
  if (autoCompactBudget !== undefined && lastKnownContextWindow !== undefined) {
    return Math.min(autoCompactBudget, lastKnownContextWindow);
  }
  return autoCompactBudget ?? lastKnownContextWindow;
}

export function normalizeClaudeTokenUsage(
  value: NonNullableUsage | Record<string, unknown> | undefined,
  contextWindow?: number,
): ThreadTokenUsageSnapshot | undefined {
  if (!value || typeof value !== "object") {
    return undefined;
  }

  const usage = value as Record<string, unknown>;
  const inputTokens = claudePromptTokensFromRawUsage(usage);
  const outputTokens = finiteClaudeTokenCountOrZero(usage.output_tokens);
  const derivedTotalProcessedTokens = inputTokens + outputTokens;
  const totalProcessedTokens =
    (typeof usage.total_tokens === "number" && Number.isFinite(usage.total_tokens)
      ? usage.total_tokens
      : undefined) ?? (derivedTotalProcessedTokens > 0 ? derivedTotalProcessedTokens : undefined);
  if (totalProcessedTokens === undefined || totalProcessedTokens <= 0) {
    return undefined;
  }

  const maxTokens = positiveFiniteNumber(contextWindow);
  const usedTokens =
    maxTokens !== undefined ? Math.min(totalProcessedTokens, maxTokens) : totalProcessedTokens;

  return {
    usedTokens,
    lastUsedTokens: usedTokens,
    ...(totalProcessedTokens > usedTokens ? { totalProcessedTokens } : {}),
    ...(inputTokens > 0 ? { inputTokens } : {}),
    ...(outputTokens > 0 ? { outputTokens } : {}),
    ...(maxTokens !== undefined ? { maxTokens } : {}),
    ...(typeof usage.tool_uses === "number" && Number.isFinite(usage.tool_uses)
      ? { toolUses: usage.tool_uses }
      : {}),
    ...(typeof usage.duration_ms === "number" && Number.isFinite(usage.duration_ms)
      ? { durationMs: usage.duration_ms }
      : {}),
  };
}

export function mergeClaudeTokenUsageSnapshot(
  previous: ThreadTokenUsageSnapshot,
  accumulated: ThreadTokenUsageSnapshot | undefined,
  contextWindow?: number,
): ThreadTokenUsageSnapshot {
  const maxTokens = positiveFiniteNumber(contextWindow);
  const usedTokens =
    maxTokens !== undefined ? Math.min(previous.usedTokens, maxTokens) : previous.usedTokens;
  const lastUsedTokens =
    previous.lastUsedTokens !== undefined
      ? maxTokens !== undefined
        ? Math.min(previous.lastUsedTokens, maxTokens)
        : previous.lastUsedTokens
      : usedTokens;
  const totalProcessedTokens = Math.max(
    previous.totalProcessedTokens ?? previous.usedTokens,
    accumulated?.totalProcessedTokens ?? accumulated?.usedTokens ?? 0,
    usedTokens,
  );

  return {
    ...previous,
    usedTokens,
    lastUsedTokens,
    ...(maxTokens !== undefined ? { maxTokens } : {}),
    ...(totalProcessedTokens > usedTokens ? { totalProcessedTokens } : {}),
  };
}

export function resolveClaudeApiModelIdContextWindowMaxTokens(
  apiModelId: string | undefined,
): number | undefined {
  if (!apiModelId) {
    return undefined;
  }
  // Bootstrap estimate only: the live SDK response takes precedence.
  // Opus/Sonnet 4.6 need extended-context opt-in; capacity remains 1M.
  return (
    claudeContextWindowTokensForOption(getClaudeContextWindowSuffix(apiModelId)) ??
    (/^claude-(?:opus|sonnet)-4-6$/u.test(apiModelId) ? 200_000 : undefined) ??
    positiveFiniteNumber(
      getModelCapabilities("claudeAgent", stripClaudeContextWindowSuffix(apiModelId))
        .contextWindowTokens,
    )
  );
}

export function resolveSelectedClaudeAutoCompactWindow(
  model: string | null | undefined,
  selectedAutoCompactWindow: string | null | undefined,
): number | undefined {
  const caps = getModelCapabilities("claudeAgent", model);
  const selected = trimOrNull(selectedAutoCompactWindow);
  // Only an explicit override is pinned; the model-native window is left to
  // Claude Code's own resolution (server tuning, settings.json, env override).
  if (
    !selected ||
    selected === getDefaultAutoCompactWindow(caps) ||
    !hasAutoCompactWindowOption(caps, selected)
  ) {
    return undefined;
  }
  return claudeContextWindowTokensForOption(selected);
}

export function resolveEffectiveClaudeContextWindow(input: {
  readonly reportedContextWindow: number | undefined;
  readonly lastKnownContextWindow: number | undefined;
}): number | undefined {
  const { reportedContextWindow, lastKnownContextWindow } = input;
  if (reportedContextWindow !== undefined && lastKnownContextWindow !== undefined) {
    // Some SDK result payloads still report the historical 200k window for
    // native-1M models. Never downgrade a known model capacity from that field.
    return Math.max(reportedContextWindow, lastKnownContextWindow);
  }
  return reportedContextWindow ?? lastKnownContextWindow;
}

function mapClaudeContextCategories(
  categories: SDKControlGetContextUsageResponse["categories"] | undefined,
): ReadonlyArray<ContextUsageCategory> {
  if (!Array.isArray(categories) || categories.length === 0) {
    return [];
  }
  const result: ContextUsageCategory[] = [];
  for (const entry of categories) {
    if (!entry || typeof entry.name !== "string" || entry.name.trim().length === 0) {
      continue;
    }
    const tokens = Math.max(0, Math.round(Number.isFinite(entry.tokens) ? entry.tokens : 0));
    const kind =
      entry.kind === "used" ||
      entry.kind === "free" ||
      entry.kind === "buffer" ||
      entry.kind === "deferred"
        ? entry.kind
        : undefined;
    result.push({
      name: entry.name,
      tokens,
      ...(kind ? { kind } : {}),
      ...(entry.isDeferred !== undefined ? { isDeferred: Boolean(entry.isDeferred) } : {}),
      ...(typeof entry.color === "string" && entry.color.trim().length > 0
        ? { color: entry.color }
        : {}),
    });
  }
  return result;
}

function nonNegativeRounded(value: number | undefined): number {
  return typeof value === "number" && Number.isFinite(value) ? Math.max(0, Math.round(value)) : 0;
}

export function formatClaudeContextUsageResult(
  usage: SDKControlGetContextUsageResponse,
): ProviderGetContextUsageResult {
  const effectiveMaxTokens =
    positiveFiniteNumber(usage.autoCompactThreshold) ??
    positiveFiniteNumber(usage.maxTokens) ??
    positiveFiniteNumber(usage.rawMaxTokens);
  const rawMaxTokens = positiveFiniteNumber(usage.rawMaxTokens);
  const autoCompactThreshold = positiveFiniteNumber(usage.autoCompactThreshold);
  const totalTokens = nonNegativeRounded(usage.totalTokens);
  const percentage =
    typeof usage.percentage === "number" && Number.isFinite(usage.percentage)
      ? Math.max(0, Math.min(100, usage.percentage))
      : effectiveMaxTokens !== undefined
        ? Math.min(100, (totalTokens / effectiveMaxTokens) * 100)
        : undefined;

  return {
    supported: true,
    live: true,
    provider: "claudeAgent",
    ...(typeof usage.model === "string" && usage.model.trim().length > 0
      ? { model: usage.model }
      : {}),
    totalTokens,
    ...(effectiveMaxTokens !== undefined ? { maxTokens: Math.round(effectiveMaxTokens) } : {}),
    ...(rawMaxTokens !== undefined ? { rawMaxTokens: Math.round(rawMaxTokens) } : {}),
    ...(autoCompactThreshold !== undefined
      ? { autoCompactThreshold: Math.round(autoCompactThreshold) }
      : {}),
    ...(percentage !== undefined ? { percentage } : {}),
    isAutoCompactEnabled: usage.isAutoCompactEnabled,
    categories: [...mapClaudeContextCategories(usage.categories)],
    mcpTools: (usage.mcpTools ?? []).map((tool) => ({
      name: tool.name,
      serverName: tool.serverName,
      tokens: nonNegativeRounded(tool.tokens),
      ...(tool.isLoaded !== undefined ? { isLoaded: tool.isLoaded } : {}),
    })),
    deferredBuiltinTools: (usage.deferredBuiltinTools ?? []).map((tool) => ({
      name: tool.name,
      tokens: nonNegativeRounded(tool.tokens),
      isLoaded: Boolean(tool.isLoaded),
    })),
    systemTools: (usage.systemTools ?? []).map((tool) => ({
      name: tool.name,
      tokens: nonNegativeRounded(tool.tokens),
    })),
    systemPromptSections: (usage.systemPromptSections ?? []).map((section) => ({
      name: section.name,
      tokens: nonNegativeRounded(section.tokens),
    })),
    memoryFiles: (usage.memoryFiles ?? []).map((file) => ({
      path: file.path,
      type: file.type,
      tokens: nonNegativeRounded(file.tokens),
    })),
    agents: (usage.agents ?? []).map((agent) => ({
      agentType: agent.agentType,
      source: agent.source,
      tokens: nonNegativeRounded(agent.tokens),
    })),
    ...(usage.skills
      ? {
          skills: {
            totalSkills: nonNegativeRounded(usage.skills.totalSkills),
            includedSkills: nonNegativeRounded(usage.skills.includedSkills),
            tokens: nonNegativeRounded(usage.skills.tokens),
            skillFrontmatter: (usage.skills.skillFrontmatter ?? []).map((skill) => ({
              name: skill.name,
              source: skill.source,
              tokens: nonNegativeRounded(skill.tokens),
            })),
          },
        }
      : {}),
    ...(usage.messageBreakdown
      ? {
          messageBreakdown: {
            toolCallTokens: nonNegativeRounded(usage.messageBreakdown.toolCallTokens),
            toolResultTokens: nonNegativeRounded(usage.messageBreakdown.toolResultTokens),
            attachmentTokens: nonNegativeRounded(usage.messageBreakdown.attachmentTokens),
            assistantMessageTokens: nonNegativeRounded(
              usage.messageBreakdown.assistantMessageTokens,
            ),
            userMessageTokens: nonNegativeRounded(usage.messageBreakdown.userMessageTokens),
            redirectedContextTokens: nonNegativeRounded(
              usage.messageBreakdown.redirectedContextTokens,
            ),
            unattributedTokens: nonNegativeRounded(usage.messageBreakdown.unattributedTokens),
            toolCallsByType: (usage.messageBreakdown.toolCallsByType ?? []).map((entry) => ({
              name: entry.name,
              callTokens: nonNegativeRounded(entry.callTokens),
              resultTokens: nonNegativeRounded(entry.resultTokens),
            })),
            attachmentsByType: (usage.messageBreakdown.attachmentsByType ?? []).map((entry) => ({
              name: entry.name,
              tokens: nonNegativeRounded(entry.tokens),
            })),
          },
        }
      : {}),
  };
}

export function snapshotFromClaudeContextUsage(
  usage: SDKControlGetContextUsageResponse,
  totalProcessedTokens?: number,
): ThreadTokenUsageSnapshot {
  const effectiveMaxTokens =
    positiveFiniteNumber(usage.autoCompactThreshold) ??
    positiveFiniteNumber(usage.maxTokens) ??
    positiveFiniteNumber(usage.rawMaxTokens);
  const rawMaxTokens = positiveFiniteNumber(usage.rawMaxTokens);
  const autoCompactThreshold = positiveFiniteNumber(usage.autoCompactThreshold);
  const usedTokens = Math.max(0, Math.round(usage.totalTokens));
  const rawApiUsage = usage.apiUsage as Record<string, unknown> | undefined;
  const inputTokens = Math.max(
    0,
    Math.round(rawApiUsage ? claudePromptTokensFromRawUsage(rawApiUsage) : 0),
  );
  const cachedInputTokens = Math.max(
    0,
    Math.round(finiteClaudeTokenCountOrZero(rawApiUsage?.cache_read_input_tokens)),
  );
  const outputTokens = Math.max(
    0,
    Math.round(finiteClaudeTokenCountOrZero(rawApiUsage?.output_tokens)),
  );
  const contextCategories = mapClaudeContextCategories(usage.categories);
  const mcpToolCount = usage.mcpTools?.length ?? 0;
  const customAgentCount = usage.agents?.length ?? 0;
  const skillCount = usage.skills?.totalSkills ?? 0;
  const memoryFileCount = usage.memoryFiles?.length ?? 0;

  return {
    usedTokens:
      effectiveMaxTokens !== undefined ? Math.min(usedTokens, effectiveMaxTokens) : usedTokens,
    lastUsedTokens: usedTokens,
    ...(effectiveMaxTokens !== undefined
      ? {
          maxTokens: Math.round(effectiveMaxTokens),
          usedPercent: Math.min(100, (usedTokens / effectiveMaxTokens) * 100),
        }
      : {}),
    ...(rawMaxTokens !== undefined ? { rawMaxTokens: Math.round(rawMaxTokens) } : {}),
    ...(autoCompactThreshold !== undefined
      ? { autoCompactThreshold: Math.round(autoCompactThreshold) }
      : {}),
    ...(totalProcessedTokens !== undefined && totalProcessedTokens > usedTokens
      ? { totalProcessedTokens }
      : {}),
    ...(inputTokens > 0 ? { inputTokens, lastInputTokens: inputTokens } : {}),
    ...(cachedInputTokens > 0
      ? { cachedInputTokens, lastCachedInputTokens: cachedInputTokens }
      : {}),
    ...(outputTokens > 0 ? { outputTokens, lastOutputTokens: outputTokens } : {}),
    compactsAutomatically: usage.isAutoCompactEnabled,
    ...(contextCategories.length > 0 ? { contextCategories: [...contextCategories] } : {}),
    ...(mcpToolCount > 0 ? { mcpToolCount } : {}),
    ...(customAgentCount > 0 ? { customAgentCount } : {}),
    ...(skillCount > 0 ? { skillCount: nonNegativeRounded(skillCount) } : {}),
    ...(memoryFileCount > 0 ? { memoryFileCount } : {}),
  };
}

export function decideClaudeContextUsageWarnings(
  rawUsage: Record<string, unknown>,
  contextBudget: number | undefined,
  emittedWarnings: ReadonlySet<string>,
): ClaudeContextUsageWarningDecisions | undefined {
  const promptTokens = claudePromptTokensFromRawUsage(rawUsage);
  if (promptTokens <= 0) {
    return undefined;
  }

  const cachedReadTokens = finiteClaudeTokenCountOrZero(rawUsage.cache_read_input_tokens);
  const uncachedTokens = Math.max(0, promptTokens - cachedReadTokens);
  const composition =
    cachedReadTokens > 0
      ? ` (${formatApproxTokens(cachedReadTokens)} cached reads, ${formatApproxTokens(uncachedTokens)} new/cache-write)`
      : "";
  const cacheWriteTokens = finiteClaudeTokenCountOrZero(rawUsage.cache_creation_input_tokens);
  const freshInputTokens = Math.max(0, finiteClaudeTokenCountOrZero(rawUsage.input_tokens));
  let first: ClaudeContextUsageWarning | undefined;

  if (
    freshInputTokens > CLAUDE_UNCACHED_INGESTION_WARNING_TOKENS &&
    !emittedWarnings.has("uncached-ingestion")
  ) {
    first = {
      key: "uncached-ingestion",
      message: `Claude reported ${formatApproxTokens(freshInputTokens)} input tokens outside cache in one request, plus ${formatApproxTokens(cacheWriteTokens)} cache writes and ${formatApproxTokens(cachedReadTokens)} cache reads. Input includes instructions, tool definitions, history and the current message; it is not a system-prompt measurement.`,
    };
  }

  const effectiveContextBudget = contextBudget ?? CLAUDE_DEFAULT_CONTEXT_WINDOW_TOKENS;
  if (
    promptTokens > effectiveContextBudget * CLAUDE_CONTEXT_WARNING_RATIO &&
    !emittedWarnings.has("near-window")
  ) {
    const warning: ClaudeContextUsageWarning = {
      key: "near-window",
      message: `Claude context is above 80% of the ${Math.round(effectiveContextBudget / 1_000)}k auto-compact budget (${formatApproxTokens(promptTokens)} logical prompt tokens${composition}). Consider compacting or starting a fresh thread; cached reads cost less than fresh input.`,
    };
    return first ? { first, second: warning } : { first: warning };
  }

  if (promptTokens > CLAUDE_DEFAULT_CONTEXT_WINDOW_TOKENS && !emittedWarnings.has("large-prompt")) {
    const warning: ClaudeContextUsageWarning = {
      key: "large-prompt",
      message: `Claude is processing ${formatApproxTokens(promptTokens)} logical prompt tokens per request${composition}. Large active contexts can consume usage faster; cached reads cost less than fresh input.`,
    };
    return first ? { first, second: warning } : { first: warning };
  }

  return first ? { first } : undefined;
}
