// FILE: effortRouter.ts
// Purpose: Rule-based per-turn effort router for providers that switch effort
//          without restarting or invalidating prompt cache (Codex, Claude Agent,
//          Antigravity ACP). Maps `auto` to a cache-safe level (low/medium/high/xhigh)
//          based on prompt complexity and escalates +1 step after a failed turn or retry.
// Layer: Server orchestration helper

import {
  AUTO_EFFORT_VALUE,
  type ClaudeApiEffort,
  type ModelSelection,
  type ProviderModelDescriptor,
} from "@saint/contracts";
import {
  AUTO_EFFORT_ROUTING_LEVELS,
  getModelCapabilities,
  type AutoEffortRoutingLevel,
} from "@saint/shared/model";

export interface ResolveAutoEffortInput {
  readonly modelSelection: ModelSelection;
  readonly prompt?: string | undefined;
  readonly previousTurnFailed?: boolean | undefined;
  readonly runtimeModel?: ProviderModelDescriptor | undefined;
}

export interface ResolveAutoEffortResult {
  readonly modelSelection: ModelSelection;
  readonly routed: boolean;
  readonly resolvedEffort?: AutoEffortRoutingLevel | undefined;
  readonly reason?: string | undefined;
}

const COMPLEX_TASK_RE =
  /\b(architect(?:ure|ural)?|refactor|migrat(?:e|ion)|race\s+condition|deadlock|concurren(?:t|cy)|security|audit|vulnerab|benchmark|optimi[sz](?:e|ation)|memory\s+leak|root\s+cause|end[- ]to[- ]end|e2e|multi[- ]file|cross[- ]package|all\s+phases|kiến\s*trúc|tái\s*cấu\s*trúc|tối\s*ưu|hiệu\s*năng|siêu\s*phức\s*tạp|phức\s*tạp|bảo\s*mật)\b/giu;

const RETRY_FAILURE_RE =
  /\b(still\s+fail(?:s|ed|ing)?|still\s+broken|error\s+persists|failed\s+again|retry|fix\s+the\s+(?:error|failure|test)|failing\s+test|vẫn\s+lỗi|chưa\s+pass|sửa\s+lại\s+lỗi|test\s+lỗi)\b/iu;

const SIMPLE_TASK_RE =
  /\b(typo|rename|comment|docstring|format|one[- ]line|single[- ]line|quick\s+question|what\s+is|explain|summarize|list\s+files|đơn\s*giản|sửa\s*1\s*dòng|đổi\s*tên|giải\s*thích\s*ngắn|tóm\s*tắt)\b/iu;

function availableCacheSafeLevels(
  provider: "codex" | "claudeAgent" | "antigravity",
  model: string,
  runtimeModel?: ProviderModelDescriptor,
): readonly AutoEffortRoutingLevel[] {
  const discovered = runtimeModel?.supportedReasoningEfforts
    ?.map((entry) => entry.value)
    .filter((value): value is AutoEffortRoutingLevel =>
      (AUTO_EFFORT_ROUTING_LEVELS as readonly string[]).includes(value),
    );
  if (discovered && discovered.length > 0) {
    return AUTO_EFFORT_ROUTING_LEVELS.filter((level) => discovered.includes(level));
  }
  const caps = getModelCapabilities(provider, model);
  const fromCaps = caps.reasoningEffortLevels
    .filter(
      (level) =>
        (AUTO_EFFORT_ROUTING_LEVELS as readonly string[]).includes(level.value) &&
        !caps.promptInjectedEffortLevels.includes(level.value),
    )
    .map((level) => level.value as AutoEffortRoutingLevel);
  if (fromCaps.length > 0) {
    return AUTO_EFFORT_ROUTING_LEVELS.filter((level) => fromCaps.includes(level));
  }
  return ["low", "medium", "high"];
}

function classifyPromptTier(prompt: string | undefined): {
  readonly baseTier: 0 | 1 | 2;
  readonly retryDetected: boolean;
  readonly reason: string;
} {
  const text = (prompt ?? "").trim();
  if (text.length === 0) {
    return { baseTier: 1, retryDetected: false, reason: "default-session-start" };
  }

  const retryDetected = RETRY_FAILURE_RE.test(text);
  const complexMatches = text.match(COMPLEX_TASK_RE)?.length ?? 0;
  const bulletCount = text.match(/^(?:\s*(?:[-*•]|\d+[.)]))\s+/gm)?.length ?? 0;
  const hasCodeFence = text.includes("```");
  const hasStackTrace = /\bat\s+\S+:\d+:\d+|\bError:|\bAssertionError|\bTS\d{4}:/u.test(text);

  if (
    text.length >= 650 ||
    bulletCount >= 4 ||
    complexMatches >= 2 ||
    (complexMatches >= 1 && (text.length >= 220 || bulletCount >= 2))
  ) {
    return { baseTier: 2, retryDetected, reason: "complex-task" };
  }

  if (
    text.length <= 180 &&
    complexMatches === 0 &&
    !retryDetected &&
    !hasCodeFence &&
    !hasStackTrace &&
    bulletCount <= 1 &&
    (SIMPLE_TASK_RE.test(text) || text.length <= 90)
  ) {
    return { baseTier: 0, retryDetected: false, reason: "simple-task" };
  }

  return { baseTier: 1, retryDetected, reason: "standard-task" };
}

function selectCacheSafeLevel(
  levels: readonly AutoEffortRoutingLevel[],
  tier: number,
): AutoEffortRoutingLevel {
  const desiredLadder: readonly AutoEffortRoutingLevel[] = ["low", "medium", "high", "xhigh"];
  const clampedTier = Math.max(0, Math.min(desiredLadder.length - 1, tier));
  const desired = desiredLadder[clampedTier]!;
  if (levels.includes(desired)) {
    return desired;
  }
  // Fall back to the nearest lower supported level (or lowest available).
  for (let i = clampedTier - 1; i >= 0; i -= 1) {
    const candidate = desiredLadder[i]!;
    if (levels.includes(candidate)) return candidate;
  }
  return levels[0] ?? "medium";
}

/**
 * Resolves `auto` effort into a concrete cache-safe effort level for a single
 * turn on Codex, Claude Agent, or Antigravity. Leaves non-`auto` selections
 * and all other providers completely untouched.
 */
export function resolveAutoModelSelectionEffort(
  input: ResolveAutoEffortInput,
): ResolveAutoEffortResult {
  const { modelSelection } = input;
  const isCodexAuto =
    modelSelection.provider === "codex" &&
    modelSelection.options?.reasoningEffort === AUTO_EFFORT_VALUE;
  const isClaudeAuto =
    modelSelection.provider === "claudeAgent" &&
    modelSelection.options?.effort === AUTO_EFFORT_VALUE;
  const isAntigravityAuto =
    modelSelection.provider === "antigravity" &&
    modelSelection.options?.reasoningEffort === AUTO_EFFORT_VALUE;

  if (!isCodexAuto && !isClaudeAuto && !isAntigravityAuto) {
    return { modelSelection, routed: false };
  }

  const levels = availableCacheSafeLevels(
    modelSelection.provider,
    modelSelection.model,
    input.runtimeModel,
  );
  const { baseTier, retryDetected, reason } = classifyPromptTier(input.prompt);
  const escalate = input.previousTurnFailed === true || retryDetected;
  // Antigravity Gemini's `high` thought level adds 2.5-3x thinking latency on
  // first-pass turns; keep first passes fast (low/medium) and only escalate to
  // high/xhigh on failure or explicit retry.
  const firstPassTier =
    modelSelection.provider === "antigravity" ? Math.min(baseTier, 1) : baseTier;
  const targetTier = escalate ? baseTier + 1 : firstPassTier;
  const resolvedEffort = selectCacheSafeLevel(levels, targetTier);
  const resolvedReason = escalate
    ? `${reason}+escalated`
    : modelSelection.provider === "antigravity" && baseTier > firstPassTier
      ? `${reason}+fast-first`
      : reason;

  if (modelSelection.provider === "codex" || modelSelection.provider === "antigravity") {
    return {
      modelSelection: {
        ...modelSelection,
        options: {
          ...modelSelection.options,
          reasoningEffort: resolvedEffort,
        },
      },
      routed: true,
      resolvedEffort,
      reason: resolvedReason,
    };
  }

  return {
    modelSelection: {
      ...modelSelection,
      options: {
        ...modelSelection.options,
        effort: resolvedEffort as Exclude<ClaudeApiEffort, "max">,
      },
    },
    routed: true,
    resolvedEffort,
    reason: resolvedReason,
  };
}
