// FILE: turnCost.logic.ts
// Purpose: What one turn cost, read from its activities, and how the answer's footer says it.
// Layer: Web chat presentation helpers
// Exports: TurnCost, recordTurnCost, turnCostsEqual, describeTurnCost

import {
  type OrchestrationThreadActivity,
  type TurnId,
  TURN_SUGGESTION_COST_ACTIVITY_KIND,
} from "@saint/contracts";

import { formatContextWindowTokens, formatCostUsd } from "~/lib/contextWindow";

export interface TurnCost {
  /** What the provider reported for the turn, subagents included. */
  readonly usd: number | null;
  /** The main chat's part of `usd`, which the server estimates. */
  readonly mainUsd: number | null;
  readonly suggestionUsd: number | null;
  /** Known without a price: Codex, and Claude's first turn after a resume. */
  readonly tokens: number | null;
}

export interface TurnCostDescription {
  readonly label: string;
  readonly parts: ReadonlyArray<{ readonly name: string; readonly value: string }>;
  readonly estimated: boolean;
}

const NOTHING: TurnCost = { usd: null, mainUsd: null, suggestionUsd: null, tokens: null };

/** A smaller difference is rounding, not a subagent. */
const MIN_SUBAGENT_SHARE = 0.005;

function amount(value: unknown): number | null {
  return typeof value === "number" && Number.isFinite(value) && value > 0 ? value : null;
}

/** Adds what `activity` says about the cost of its turn, if anything. */
export function recordTurnCost(
  costs: Map<TurnId, TurnCost>,
  activity: OrchestrationThreadActivity,
): void {
  if (activity.turnId === null) return;
  const payload = activity.payload as Record<string, unknown> | null;
  if (typeof payload !== "object" || payload === null) return;
  const known = costs.get(activity.turnId) ?? NOTHING;
  if (activity.kind === "turn.completed") {
    const usd = amount(payload.totalCostUsd);
    const tokens = amount(payload.mainLoopTokens) ?? known.tokens;
    if (usd === null && tokens === null) return;
    costs.set(activity.turnId, { ...known, usd, mainUsd: amount(payload.mainLoopCostUsd), tokens });
  } else if (activity.kind === TURN_SUGGESTION_COST_ACTIVITY_KIND) {
    const usd = amount(payload.totalCostUsd);
    if (usd === null) return;
    costs.set(activity.turnId, { ...known, suggestionUsd: (known.suggestionUsd ?? 0) + usd });
  } else if (activity.kind === "context-window.updated") {
    const tokens = amount(payload.turnTokens);
    if (tokens !== null) costs.set(activity.turnId, { ...known, tokens });
  }
}

export function turnCostsEqual(a: TurnCost | undefined, b: TurnCost | undefined): boolean {
  if (a === b) return true;
  return (
    a !== undefined &&
    b !== undefined &&
    a.usd === b.usd &&
    a.mainUsd === b.mainUsd &&
    a.suggestionUsd === b.suggestionUsd &&
    a.tokens === b.tokens
  );
}

export function describeTurnCost(cost: TurnCost): TurnCostDescription | null {
  const suggestion =
    cost.suggestionUsd === null
      ? []
      : [{ name: "Suggestion", value: formatCostUsd(cost.suggestionUsd) }];
  if (cost.usd === null) {
    // A suggestion's price alone would read as the price of the answer.
    if (cost.tokens === null) return null;
    const label = `${formatContextWindowTokens(cost.tokens)} tokens`;
    return { label, parts: suggestion, estimated: false };
  }
  const label = formatCostUsd(cost.usd + (cost.suggestionUsd ?? 0));
  const subagents = cost.mainUsd === null ? 0 : cost.usd - cost.mainUsd;
  const estimated = subagents > cost.usd * MIN_SUBAGENT_SHARE;
  const main = estimated
    ? [
        { name: "Main chat", value: `≈ ${formatCostUsd(cost.usd - subagents)}` },
        { name: "Subagents", value: `≈ ${formatCostUsd(subagents)}` },
      ]
    : [{ name: "Main chat", value: formatCostUsd(cost.usd) }];
  return { label, parts: [...main, ...suggestion], estimated };
}
