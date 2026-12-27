// FILE: -backgroundShellBatch.ts
// Purpose: Collects shell updates of threads nobody is looking at, so a burst that arrives over
//          several browser tasks becomes one store write. Each host's shell fence owns one batch.
// Layer: Web shell stream helpers
// Exports: canBatchBackgroundShell, createBackgroundShellBatch, flushBackgroundShellUpdates

import type { OrchestrationShellStreamEvent, OrchestrationThreadShell } from "@saint/contracts";

import type { AppState } from "../storeState";

export type ShellThreadUpdate = Extract<OrchestrationShellStreamEvent, { kind: "thread-upserted" }>;

const BATCH_WINDOW_MS = 16;

/**
 * Only plain metadata (title, activity time, branch, ...) of a known thread may wait. New and
 * archived threads, anything that asks for attention, and every session or turn transition is
 * applied at once: notifications and the queue compare consecutive states of those.
 */
export function canBatchBackgroundShell(state: AppState, thread: OrchestrationThreadShell) {
  const previous = state.threadShellById?.[thread.id];
  if (!previous) return false;
  const turn = state.threadTurnStateById?.[thread.id]?.latestTurn;
  return (
    !previous.archivedAt &&
    !thread.archivedAt &&
    !previous.hasPendingApprovals &&
    !thread.hasPendingApprovals &&
    !previous.hasPendingUserInput &&
    !thread.hasPendingUserInput &&
    Boolean(previous.hasActionableProposedPlan) === Boolean(thread.hasActionableProposedPlan) &&
    Boolean(previous.claudeCacheReview) === Boolean(thread.claudeCacheReview) &&
    (previous.snoozedUntil ?? null) === (thread.snoozedUntil ?? null) &&
    (previous.snoozeReminderAt ?? null) === (thread.snoozeReminderAt ?? null) &&
    state.threadSessionById?.[thread.id]?.orchestrationStatus === thread.session?.status &&
    turn?.turnId === thread.latestTurn?.turnId &&
    turn?.state === thread.latestTurn?.state &&
    turn?.completedAt === thread.latestTurn?.completedAt
  );
}

const waitingFlushes = new Set<() => void>();
let visibilityAttached = false;

/** Applies what every host still has waiting, for a reader that needs the store to be current. */
export function flushBackgroundShellUpdates(): void {
  for (const flush of waitingFlushes) flush();
}

export function createBackgroundShellBatch(
  publish: (events: readonly ShellThreadUpdate[]) => void,
  limit: number,
) {
  let pending: ShellThreadUpdate[] = [];
  let timer: ReturnType<typeof setTimeout> | undefined;
  const flush = () => {
    if (pending.length === 0) return;
    clearTimeout(timer);
    waitingFlushes.delete(flush);
    const batch = pending;
    pending = [];
    publish(batch);
  };
  return {
    flush,
    push(event: ShellThreadUpdate) {
      pending.push(event);
      if (pending.length >= limit) return flush();
      if (pending.length > 1) return;
      waitingFlushes.add(flush);
      attachVisibilityFlush();
      // A timer, not an animation frame: when painting is slow an overdue frame can run between
      // every two socket messages, which would undo the batching. Hidden pages get no frames.
      timer = setTimeout(flush, BATCH_WINDOW_MS);
    },
  };
}

// A hidden page's timers can run a second late, so catch up as soon as it is shown again.
function attachVisibilityFlush(): void {
  if (visibilityAttached || typeof document === "undefined") return;
  visibilityAttached = true;
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "visible") flushBackgroundShellUpdates();
  });
}
