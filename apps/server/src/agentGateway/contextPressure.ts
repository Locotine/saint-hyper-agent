// FILE: contextPressure.ts
// Purpose: Evaluates thread context-window fill from projected `context-window.updated`
//          activities and formats a compact `saint_fork_continue` suggestion once context
//          reaches FORK_CONTINUE_CONTEXT_THRESHOLD (70%).
// Layer: Agent gateway helper

import {
  contextUsedFraction,
  FORK_CONTINUE_CONTEXT_THRESHOLD,
} from "../orchestration/forkContinue.ts";
import { SAINT_TOOL_DISPATCH_TOOL } from "./toolDisclosure.ts";

export const CONTEXT_PRESSURE_ACTIVITY_KINDS = [
  "context-window.updated",
  "context-compaction",
] as const;

export interface ContextPressureActivitySample {
  readonly kind: string;
  readonly tone?: string | undefined;
  readonly payload: unknown;
}

export interface ThreadContextPressure {
  readonly usedPercent: number;
  readonly thresholdPercent: number;
  readonly suggestForkContinue: boolean;
  readonly hint?: string | undefined;
}

export interface EvaluateContextPressureOptions {
  /** Whether the caller can actually invoke `saint_fork_continue` (capability + service). */
  readonly forkContinueAvailable?: boolean | undefined;
  /** True when `saint_fork_continue` is behind `saint_tool_call` (grouped disclosure). */
  readonly viaToolDispatch?: boolean | undefined;
  /** True when activities are ordered newest-first (as returned by ThreadDiagnosticsQuery.listActivities). */
  readonly newestFirst?: boolean | undefined;
}

function isCompletedCompaction(activity: ContextPressureActivitySample): boolean {
  if (activity.kind !== "context-compaction") return false;
  if (activity.tone === "error") return false;
  const payload = activity.payload;
  if (payload && typeof payload === "object" && !Array.isArray(payload)) {
    const status = (payload as Record<string, unknown>).status;
    if (status !== undefined && status !== "completed") return false;
  }
  return true;
}

export function formatForkContinueHint(input: {
  readonly usedPercent: number;
  readonly thresholdPercent: number;
  readonly viaToolDispatch?: boolean | undefined;
}): string {
  const invocation = input.viaToolDispatch
    ? `${SAINT_TOOL_DISPATCH_TOOL}({ name: "saint_fork_continue", arguments: { reason: "context full" } })`
    : `saint_fork_continue({ reason: "context full" })`;
  return `[Saint context ${input.usedPercent}% >= ${input.thresholdPercent}%] Context window is getting full. Call ${invocation} at a clean stopping point to carry this work into a fresh session without losing progress.`;
}

export function evaluateThreadContextPressure(
  activities: ReadonlyArray<ContextPressureActivitySample>,
  options: EvaluateContextPressureOptions = {},
): ThreadContextPressure | null {
  const ordered = options.newestFirst === false ? [...activities].reverse() : activities;
  for (const activity of ordered) {
    if (isCompletedCompaction(activity)) {
      // Context was compacted more recently than any prior context-window.updated sample.
      return null;
    }
    if (activity.kind !== "context-window.updated") continue;
    const fraction = contextUsedFraction(activity.payload);
    if (fraction === null || !Number.isFinite(fraction)) return null;
    const clamped = Math.max(0, Math.min(1, fraction));
    const usedPercent = Math.round(clamped * 1000) / 10;
    const thresholdPercent = Math.round(FORK_CONTINUE_CONTEXT_THRESHOLD * 100);
    const suggestForkContinue =
      clamped >= FORK_CONTINUE_CONTEXT_THRESHOLD && options.forkContinueAvailable !== false;
    return {
      usedPercent,
      thresholdPercent,
      suggestForkContinue,
      ...(suggestForkContinue
        ? {
            hint: formatForkContinueHint({
              usedPercent,
              thresholdPercent,
              viaToolDispatch: options.viaToolDispatch,
            }),
          }
        : {}),
    };
  }
  return null;
}
