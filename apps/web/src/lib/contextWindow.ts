import {
  ClaudeCacheObservation,
  ContextUsageCategory,
  type ProviderKind,
  type OrchestrationThreadActivity,
  type ThreadTokenUsageSnapshot,
} from "@saint/contracts";
import {
  contextWindowId,
  contextWindowTokens,
  normalizeModelSlug,
  stripClaudeContextWindowSuffix,
} from "@saint/shared/model";
import { Schema } from "effect";

const decodeClaudeCacheObservation = Schema.decodeUnknownOption(ClaudeCacheObservation);
const decodeContextUsageCategories = Schema.decodeUnknownOption(Schema.Array(ContextUsageCategory));

function readClaudeCacheObservation(value: unknown): ClaudeCacheObservation | null {
  const decoded = decodeClaudeCacheObservation(value);
  return decoded._tag === "Some" ? decoded.value : null;
}

function readContextUsageCategories(value: unknown): ReadonlyArray<ContextUsageCategory> | null {
  if (!Array.isArray(value) || value.length === 0) {
    return null;
  }
  const decoded = decodeContextUsageCategories(value);
  return decoded._tag === "Some" && decoded.value.length > 0 ? decoded.value : null;
}

function asRecord(value: unknown): Record<string, unknown> | null {
  return value && typeof value === "object" ? (value as Record<string, unknown>) : null;
}

function asFiniteNumber(value: unknown): number | null {
  return typeof value === "number" && Number.isFinite(value) ? value : null;
}

function asBoolean(value: unknown): boolean | null {
  return typeof value === "boolean" ? value : null;
}

function asContextWindowPercent(value: unknown): number | null {
  const percent = asFiniteNumber(value);
  if (percent === null) {
    return null;
  }
  return Math.max(0, Math.min(100, percent));
}

type NullableContextWindowUsage = {
  readonly [Key in keyof ThreadTokenUsageSnapshot]: undefined extends ThreadTokenUsageSnapshot[Key]
    ? Exclude<ThreadTokenUsageSnapshot[Key], undefined> | null
    : ThreadTokenUsageSnapshot[Key];
};

export type ContextWindowSnapshot = NullableContextWindowUsage & {
  readonly remainingTokens: number | null;
  readonly usedPercentage: number | null;
  readonly remainingPercentage: number | null;
  readonly updatedAt: string;
};

export interface ContextWindowState {
  readonly snapshot: ContextWindowSnapshot | null;
  readonly invalidatedByCompaction: boolean;
}

export interface ContextWindowSelectionStatus {
  readonly activeLabel: string | null;
  readonly selectedLabel: string | null;
  readonly pendingSelectedLabel: string | null;
}

export interface ContextWindowMeterDisplay {
  readonly usedPercentageLabel: string | null;
  readonly tokenUsageLabel: string;
  readonly hasReliableTokenRatio: boolean;
  readonly normalizedPercentage: number;
  readonly compactLabel: string;
  readonly ariaLabel: string;
}

export function isCompletedContextCompaction(activity: OrchestrationThreadActivity): boolean {
  if (activity.kind !== "context-compaction") {
    return false;
  }
  const payload = asRecord(activity.payload);
  return payload?.state === "compacted" || payload?.status === "completed";
}

// Read the latest token-usage snapshot emitted by the runtime.
export function deriveLatestContextWindowState(
  activities: ReadonlyArray<OrchestrationThreadActivity>,
): ContextWindowState {
  for (let index = activities.length - 1; index >= 0; index -= 1) {
    const activity = activities[index];
    if (!activity) {
      continue;
    }
    // A new configuration starts a new reporting epoch. Old usage cannot
    // establish the effective threshold of a resumed or switched session.
    if (activity.kind === "context-window.configured") {
      return { snapshot: null, invalidatedByCompaction: false };
    }
    if (isCompletedContextCompaction(activity)) {
      return { snapshot: null, invalidatedByCompaction: true };
    }
    if (activity.kind !== "context-window.updated") {
      continue;
    }

    const payload = asRecord(activity.payload);
    const rawUsedTokens = asFiniteNumber(payload?.usedTokens);
    const usedTokens = rawUsedTokens ?? 0;
    const payloadUsedPercent = asContextWindowPercent(payload?.usedPercent);
    const maxTokens = asFiniteNumber(payload?.maxTokens);
    if (usedTokens <= 0 && payloadUsedPercent === null && (maxTokens === null || maxTokens <= 0)) {
      continue;
    }

    const usedPercentage =
      payloadUsedPercent ??
      (maxTokens !== null && maxTokens > 0 ? Math.min(100, (usedTokens / maxTokens) * 100) : null);
    const hasReliableTokenUsage =
      rawUsedTokens !== null &&
      (usedTokens > 0 || payloadUsedPercent === null || (maxTokens !== null && maxTokens > 0));
    const remainingTokens =
      maxTokens !== null && hasReliableTokenUsage
        ? Math.max(0, Math.round(maxTokens - usedTokens))
        : null;
    const remainingPercentage = usedPercentage !== null ? Math.max(0, 100 - usedPercentage) : null;

    return {
      snapshot: {
        claudeCache: readClaudeCacheObservation(payload?.claudeCache),
        usedTokens,
        usedPercent: payloadUsedPercent,
        // Older Claude totals counted completed content blocks repeatedly.
        // Keep the context meter, but withhold an unverifiable lifetime counter.
        totalProcessedTokens:
          payload?.provider === "claudeAgent" && payload.tokenAccountingVersion !== 1
            ? null
            : asFiniteNumber(payload?.totalProcessedTokens),
        tokenAccountingVersion: payload?.tokenAccountingVersion === 1 ? 1 : null,
        maxTokens,
        rawMaxTokens: asFiniteNumber(payload?.rawMaxTokens),
        autoCompactThreshold: asFiniteNumber(payload?.autoCompactThreshold),
        remainingTokens,
        usedPercentage,
        remainingPercentage,
        inputTokens: asFiniteNumber(payload?.inputTokens),
        cachedInputTokens: asFiniteNumber(payload?.cachedInputTokens),
        outputTokens: asFiniteNumber(payload?.outputTokens),
        reasoningOutputTokens: asFiniteNumber(payload?.reasoningOutputTokens),
        lastUsedTokens: asFiniteNumber(payload?.lastUsedTokens),
        lastInputTokens: asFiniteNumber(payload?.lastInputTokens),
        lastCachedInputTokens: asFiniteNumber(payload?.lastCachedInputTokens),
        lastOutputTokens: asFiniteNumber(payload?.lastOutputTokens),
        lastReasoningOutputTokens: asFiniteNumber(payload?.lastReasoningOutputTokens),
        toolUses: asFiniteNumber(payload?.toolUses),
        durationMs: asFiniteNumber(payload?.durationMs),
        compactsAutomatically: asBoolean(payload?.compactsAutomatically) ?? false,
        contextCategories: readContextUsageCategories(payload?.contextCategories),
        mcpToolCount: asFiniteNumber(payload?.mcpToolCount),
        customAgentCount: asFiniteNumber(payload?.customAgentCount),
        skillCount: asFiniteNumber(payload?.skillCount),
        memoryFileCount: asFiniteNumber(payload?.memoryFileCount),
        updatedAt: activity.createdAt,
      },
      invalidatedByCompaction: false,
    };
  }

  return { snapshot: null, invalidatedByCompaction: false };
}

export interface ObservedClaudeContextBudget {
  readonly model: string;
  readonly maxTokens: number;
  /** The model's whole window, when the runtime reported it. */
  readonly rawMaxTokens?: number;
}

/** The context window a configuration activity applies: "auto" when cleared, else its size. */
function configuredContextWindowKey(activity: OrchestrationThreadActivity): string {
  const payload = asRecord(activity.payload);
  if (payload?.cleared === true) return "auto";
  return String(asFiniteNumber(payload?.maxTokens) ?? "unknown");
}

/**
 * The context budget the runtime reported for the newest observed Claude model, held at
 * the largest value seen while the configured context window stays the same.
 *
 * Every session start reconfigures the window, and each turn first reports a provisional
 * budget from the model catalog (e.g. 200k) that the live session corrects at the end of
 * the turn (e.g. 1M); usage without a cache observation (task usage) carries no model.
 * Reading each snapshot on its own made the composer label flip between "(200k)", nothing,
 * and "(1M)" for the same model while a turn ran. The server only ever raises its
 * corrected window, so the largest report for one model under one configuration is the
 * stable answer. Compaction shrinks usage, not the window, so it does not reset this.
 */
export function deriveObservedClaudeContextBudget(
  activities: ReadonlyArray<OrchestrationThreadActivity>,
): ObservedClaudeContextBudget | null {
  // Walking back, reports gather until the configuration they ran under is reached; they
  // count only if that configuration matches the newest one.
  const counted: ObservedClaudeContextBudget[] = [];
  let pending: ObservedClaudeContextBudget[] = [];
  let newestConfiguredKey: string | null = null;
  for (let index = activities.length - 1; index >= 0; index -= 1) {
    const activity = activities[index];
    if (!activity) continue;
    // A completed handoff can change accounts even with the same model and Auto
    // configuration. Its previous runtime budget is no longer evidence.
    if (activity.kind === "provider.handoff") break;
    if (activity.kind === "context-window.configured") {
      const key = configuredContextWindowKey(activity);
      newestConfiguredKey ??= key;
      if (key !== newestConfiguredKey) break;
      counted.push(...pending);
      pending = [];
      continue;
    }
    if (activity.kind !== "context-window.updated") continue;
    const payload = asRecord(activity.payload);
    const model = readClaudeCacheObservation(payload?.claudeCache)?.model;
    const maxTokens = asFiniteNumber(payload?.maxTokens);
    if (!model || maxTokens === null || maxTokens <= 0) continue;
    const rawMaxTokens = asFiniteNumber(payload?.rawMaxTokens);
    pending.push({ model, maxTokens, ...(rawMaxTokens !== null ? { rawMaxTokens } : {}) });
  }
  // A history that never recorded its configuration still has one running session.
  if (newestConfiguredKey === null) counted.push(...pending);
  const newestModel = counted[0]?.model;
  if (newestModel === undefined) return null;
  const reports = counted.filter((entry) => entry.model === newestModel);
  const rawMaxTokens = Math.max(0, ...reports.map((entry) => entry.rawMaxTokens ?? 0));
  return {
    model: newestModel,
    maxTokens: Math.max(...reports.map((entry) => entry.maxTokens)),
    ...(rawMaxTokens > 0 ? { rawMaxTokens } : {}),
  };
}

// Configuration identifies the applied target, never the runtime denominator.
export function deriveAppliedContextWindowSelection(
  activities: ReadonlyArray<OrchestrationThreadActivity>,
): string | null {
  const activity = activities.findLast((item) => item.kind === "context-window.configured");
  const payload = asRecord(activity?.payload);
  if (payload?.cleared === true) return "auto";
  const maxTokens = asFiniteNumber(payload?.maxTokens);
  return maxTokens === null || maxTokens <= 0 ? null : contextWindowId(maxTokens);
}

export function deriveSelectedContextWindowSnapshot(
  selectedValue: string | null | undefined,
): ContextWindowSnapshot | null {
  const maxTokens = contextWindowTokens(selectedValue);
  if (maxTokens === null) {
    return null;
  }

  return {
    claudeCache: null,
    usedTokens: 0,
    usedPercent: null,
    totalProcessedTokens: null,
    tokenAccountingVersion: null,
    maxTokens,
    remainingTokens: maxTokens,
    usedPercentage: 0,
    remainingPercentage: 100,
    inputTokens: null,
    cachedInputTokens: null,
    outputTokens: null,
    reasoningOutputTokens: null,
    lastUsedTokens: null,
    lastInputTokens: null,
    lastCachedInputTokens: null,
    lastOutputTokens: null,
    lastReasoningOutputTokens: null,
    toolUses: null,
    durationMs: null,
    compactsAutomatically: false,
    updatedAt: "",
  };
}

export function resolveAntigravityContextWindowMaxTokens(model: string | null | undefined): number {
  const normalized = (model ?? "").trim().toLowerCase();
  if (normalized.includes("gpt-oss")) return 131_072;
  if (normalized.includes("claude")) return 250_000;
  if (normalized.includes("flash") && normalized.includes("image")) return 65_536;
  return 1_048_576;
}

export function deriveAntigravityFallbackContextWindowSnapshot(
  model: string | null | undefined,
  messages: ReadonlyArray<{ readonly text?: string }> = [],
): ContextWindowSnapshot {
  const maxTokens = resolveAntigravityContextWindowMaxTokens(model);
  let totalChars = 0;
  for (const message of messages) {
    if (typeof message?.text === "string") {
      totalChars += message.text.length;
    }
  }
  const usedTokens = totalChars > 0 ? Math.max(1, Math.round(totalChars / 4)) : 0;
  const remainingTokens = Math.max(0, maxTokens - usedTokens);
  const usedPercentage = Math.min(100, (usedTokens / maxTokens) * 100);
  const remainingPercentage = Math.max(0, 100 - usedPercentage);
  return {
    claudeCache: null,
    usedTokens,
    usedPercent: null,
    totalProcessedTokens: usedTokens > 0 ? usedTokens : null,
    tokenAccountingVersion: null,
    maxTokens,
    remainingTokens,
    usedPercentage,
    remainingPercentage,
    inputTokens: null,
    cachedInputTokens: null,
    outputTokens: null,
    reasoningOutputTokens: null,
    lastUsedTokens: usedTokens > 0 ? usedTokens : null,
    lastInputTokens: null,
    lastCachedInputTokens: null,
    lastOutputTokens: null,
    lastReasoningOutputTokens: null,
    toolUses: null,
    durationMs: null,
    compactsAutomatically: true,
    updatedAt: "",
  };
}

function formatPercentage(value: number | null): string | null {
  if (value === null || !Number.isFinite(value)) {
    return null;
  }
  if (value < 10) {
    return `${value.toFixed(1).replace(/\.0$/, "")}%`;
  }
  return `${Math.round(value)}%`;
}

export function deriveContextWindowMeterDisplay(
  usage: ContextWindowSnapshot,
): ContextWindowMeterDisplay {
  const usedPercentageLabel = formatPercentage(usage.usedPercentage);
  const tokenUsageLabel = formatContextWindowTokens(usage.usedTokens);
  const hasReliableTokenRatio =
    usage.maxTokens !== null &&
    (usage.usedTokens > 0 || usage.usedPercent === null || usage.remainingTokens !== null);
  const normalizedPercentage = Math.max(0, Math.min(100, usage.usedPercentage ?? 0));
  return {
    usedPercentageLabel,
    tokenUsageLabel,
    hasReliableTokenRatio,
    normalizedPercentage,
    compactLabel:
      usage.usedPercentage !== null ? `${Math.round(usage.usedPercentage)}%` : tokenUsageLabel,
    ariaLabel: usedPercentageLabel
      ? `Context window ${usedPercentageLabel} used`
      : `Context window ${tokenUsageLabel} tokens used`,
  };
}

export function deriveCumulativeCostUsd(
  activities: ReadonlyArray<OrchestrationThreadActivity>,
): number | null {
  // A provider that reports `cumulativeCostUsd` gives a running session total; a provider that
  // reports only `totalCostUsd` gives a per-turn delta. When both appear, the latest cumulative
  // already includes every delta up to its own turn, so only deltas seen *after* it may be added.
  // Summing all deltas on top of the cumulative double-counted the earlier ones.
  let cumulativeBase: number | null = null;
  let deltaSinceCumulative = 0;
  let foundAny = false;
  for (const activity of activities) {
    if (activity.kind !== "turn.completed") continue;
    const payload = asRecord(activity.payload);
    const cumulativeCost = asFiniteNumber(payload?.cumulativeCostUsd);
    if (cumulativeCost !== null) {
      cumulativeBase = cumulativeCost;
      deltaSinceCumulative = 0;
      foundAny = true;
      continue;
    }
    const cost = asFiniteNumber(payload?.totalCostUsd);
    if (cost === null) continue;
    deltaSinceCumulative += cost;
    foundAny = true;
  }
  if (!foundAny) return null;
  return (cumulativeBase ?? 0) + deltaSinceCumulative;
}

function formatContextWindowSelectionLabel(value: string | null | undefined): string | null {
  if (typeof value !== "string") {
    return null;
  }
  const normalized = value.trim().toLowerCase();
  if (!normalized) {
    return null;
  }
  if (normalized === "auto") return "Auto";
  return normalized.replace(/m$/u, "M");
}

interface WindowReport {
  readonly maxTokens?: number | null | undefined;
  readonly rawMaxTokens?: number | null | undefined;
}

/**
 * The window behind the usable tokens a provider reports, which leave out what it reserves for
 * compaction. `windows` are the sizes the provider offers for the model.
 */
export function inferContextWindowSelectionValue(
  reported: WindowReport | null,
  windows: ReadonlyArray<string> = [],
): string | null {
  const maxTokens = reported?.maxTokens ?? null;
  if (maxTokens === null || !Number.isFinite(maxTokens) || maxTokens <= 0) {
    return null;
  }
  const sizes = [...windows.map(contextWindowTokens), reported?.rawMaxTokens ?? null];
  let closest: { size: number; distance: number } | null = null;
  for (const size of sizes) {
    if (size === null || size <= 0) continue;
    const distance = Math.abs(maxTokens - size) / size;
    if (distance <= 0.2 && (closest === null || distance < closest.distance)) {
      closest = { size, distance };
    }
  }
  return closest === null ? null : contextWindowId(closest.size);
}

function observedWindowLabel(
  reported: WindowReport | null,
  windows: ReadonlyArray<string> | undefined,
): string | null {
  if (reported?.maxTokens == null) return null;
  return formatContextWindowSelectionLabel(
    inferContextWindowSelectionValue(reported, windows) ??
      formatContextWindowTokens(reported.maxTokens),
  );
}

export function deriveContextWindowSelectionStatus(input: {
  activeSnapshot: ContextWindowSnapshot | null;
  appliedValue?: string | null;
  selectedValue: string | null | undefined;
  /** The windows the provider offers for the model. */
  windows?: ReadonlyArray<string>;
}): ContextWindowSelectionStatus {
  const activeValue =
    input.appliedValue === undefined
      ? inferContextWindowSelectionValue(input.activeSnapshot, input.windows)
      : input.appliedValue;
  const selectedValue = input.selectedValue?.trim().toLowerCase() ?? null;
  const activeLabel =
    input.appliedValue === undefined
      ? observedWindowLabel(input.activeSnapshot, input.windows)
      : formatContextWindowSelectionLabel(activeValue);
  const selectedLabel = formatContextWindowSelectionLabel(selectedValue);
  const pendingSelectedLabel =
    selectedLabel !== null && activeValue !== null && selectedValue !== activeValue
      ? selectedLabel
      : null;

  return {
    activeLabel,
    selectedLabel,
    pendingSelectedLabel,
  };
}

// Budget is runtime evidence; the configured mode remains a separate target.
export function deriveComposerContextWindowLabel(input: {
  provider: ProviderKind;
  model: string;
  snapshot: ContextWindowSnapshot | null;
  status: ContextWindowSelectionStatus;
  /** Stable budget from `deriveObservedClaudeContextBudget`; preferred over the snapshot's. */
  observedBudget?: ObservedClaudeContextBudget | null;
  /** The windows the provider offers for the model. */
  windows?: ReadonlyArray<string>;
}): string | null {
  if (input.provider !== "claudeAgent") {
    const { selectedLabel, activeLabel, pendingSelectedLabel } = input.status;
    if (selectedLabel === null) return null;
    return pendingSelectedLabel
      ? `(${activeLabel} · ${pendingSelectedLabel} next)`
      : `(${selectedLabel})`;
  }
  const observedModel =
    input.observedBudget === undefined
      ? input.snapshot?.claudeCache?.model
      : input.observedBudget?.model;
  const observed = input.observedBudget === undefined ? input.snapshot : input.observedBudget;
  const sameModel =
    observedModel !== undefined &&
    stripClaudeContextWindowSuffix(normalizeModelSlug(observedModel, "claudeAgent") ?? "") ===
      stripClaudeContextWindowSuffix(normalizeModelSlug(input.model, "claudeAgent") ?? "");
  const budget = sameModel ? observedWindowLabel(observed, input.windows) : null;
  const { selectedLabel, activeLabel, pendingSelectedLabel } = input.status;
  const pending = pendingSelectedLabel ?? (!sameModel ? selectedLabel : null);
  if (budget) return pending ? `(${budget} · ${pending} next)` : `(${budget})`;
  if (selectedLabel === null || (selectedLabel === "Auto" && !pendingSelectedLabel)) return null;
  return `(${selectedLabel} ${pending || activeLabel === null ? "next" : "target"})`;
}

export function formatCostUsd(value: number): string {
  if (value < 0.0001) return `$${value.toFixed(6)}`;
  if (value < 0.001) return `$${value.toFixed(5)}`;
  if (value < 0.01) return `$${value.toFixed(4)}`;
  if (value < 0.1) return `$${value.toFixed(3)}`;
  return `$${value.toFixed(2)}`;
}

export function formatContextWindowTokens(value: number | null | undefined): string {
  if (value == null || !Number.isFinite(value)) {
    return "0";
  }
  if (value < 1_000) {
    return `${Math.round(value)}`;
  }
  if (value < 10_000) {
    return `${(value / 1_000).toFixed(1).replace(/\.0$/, "")}k`;
  }
  if (value < 1_000_000) {
    return `${Math.round(value / 1_000)}k`;
  }
  return `${(value / 1_000_000).toFixed(1).replace(/\.0$/, "")}m`;
}
