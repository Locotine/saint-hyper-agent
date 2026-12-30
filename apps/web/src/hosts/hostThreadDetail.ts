// FILE: hostThreadDetail.ts
// Purpose: Streams one remote host thread's detail (messages, activities, session) into that
//          host's store while a view shows it. This computer's threads keep EventRouter's lease
//          machinery; a remote thread needs only snapshot-then-events on the host's transport,
//          which restarts the stream (and sends a fresh snapshot) after a reconnect.
// Layer: Web host connections
// Exports: followHostThread, useHostThreadDetail

import type { NativeApi, OrchestrationEvent, ThreadId } from "@saint/contracts";
import { LOCAL_HOST_ID, type HostId } from "@saint/shared/hostId";
import { useQueryClient } from "@tanstack/react-query";
import { useEffect, useSyncExternalStore } from "react";

import { refreshGitQueriesForCwdsAfterActivity } from "../lib/gitReactQuery";
import { invalidateProjectFileQueriesForCwdsAfterActivity } from "../lib/projectReactQuery";
import { registerIdleCacheReclaimer } from "../lib/rendererIdleCacheRegistry";
import { coalesceOrchestrationUiEvents } from "../orchestrationEventCoalescing";
import { flushBackgroundShellUpdates } from "../routes/-backgroundShellBatch";
import {
  getProjectFileInvalidationThreadIdForEvent,
  getTurnDiffInvalidationThreadIdForEvent,
  resolveGitInvalidationCwdForThreadId,
  shouldInvalidateGitQueriesForEvent,
} from "../routes/-rootEventInvalidation";

import type { HostStore } from "../store";
import type { AppState } from "../storeState";
import { registerThreadDetailSyncRetry } from "../threadDetailSyncRetry";
import { hostStores } from "./hostStores";
import { apiFor } from "./hostScope";

/** Events that land before the first snapshot wait for it; past this they are dropped (the snapshot covers them). */
const PENDING_EVENT_LIMIT = 500;
/** Trailing coalesce window for remote streaming deltas and activity bursts (matches local EventRouter). */
const DEFAULT_REMOTE_STREAM_FLUSH_MS = 100;
const IMMEDIATE_STREAM_MESSAGE_ID_LIMIT = 256;
/** Bounded LRU budget for detached remote thread detail slices kept warm per remote host. */
export const MAX_REMOTE_HOST_RETAINED_THREAD_DETAILS = 16;

const activeRemoteThreadCountsByHost = new Map<HostId, Map<ThreadId, number>>();
const remoteThreadDetailLruByHost = new Map<HostId, Set<ThreadId>>();

function isRemoteThreadDetailEvictionUnsafe(state: AppState, threadId: ThreadId): boolean {
  const sidebarThread = state.sidebarThreadSummaryById?.[threadId];
  if (sidebarThread) {
    if (
      sidebarThread.hasPendingApprovals ||
      sidebarThread.hasPendingUserInput ||
      sidebarThread.hasActionableProposedPlan ||
      sidebarThread.hasLiveTailWork ||
      sidebarThread.latestTurn?.state === "running"
    ) {
      return true;
    }
    const summaryStatus = sidebarThread.session?.orchestrationStatus;
    if (summaryStatus && summaryStatus !== "idle" && summaryStatus !== "stopped") {
      return true;
    }
  }

  const session = state.threadSessionById?.[threadId];
  const turnState = state.threadTurnStateById?.[threadId];
  const orchestrationStatus = session?.orchestrationStatus;
  return (
    Boolean(
      orchestrationStatus && orchestrationStatus !== "idle" && orchestrationStatus !== "stopped",
    ) ||
    turnState?.latestTurn?.state === "running" ||
    turnState?.pendingSourceProposedPlan !== undefined
  );
}

function touchRemoteThreadLru(hostId: HostId, threadId: ThreadId): Set<ThreadId> {
  let lru = remoteThreadDetailLruByHost.get(hostId);
  if (!lru) {
    lru = new Set<ThreadId>();
    remoteThreadDetailLruByHost.set(hostId, lru);
  }
  lru.delete(threadId);
  lru.add(threadId);
  return lru;
}

/** Whether a view currently shows this remote thread, so its updates must not wait. */
export function isRemoteHostThreadFollowed(hostId: HostId, threadId: ThreadId): boolean {
  return (activeRemoteThreadCountsByHost.get(hostId)?.get(threadId) ?? 0) > 0;
}

export function retainRemoteHostThreadDetail(hostId: HostId, threadId: ThreadId): void {
  if (hostId === LOCAL_HOST_ID) return;
  // The view starts from the newest shell, and its detail snapshot must not land under an older one.
  flushBackgroundShellUpdates();
  let counts = activeRemoteThreadCountsByHost.get(hostId);
  if (!counts) {
    counts = new Map<ThreadId, number>();
    activeRemoteThreadCountsByHost.set(hostId, counts);
  }
  counts.set(threadId, (counts.get(threadId) ?? 0) + 1);
  touchRemoteThreadLru(hostId, threadId);
}

export function releaseRemoteHostThreadDetail(
  hostId: HostId,
  threadId: ThreadId,
  store: Pick<HostStore, "getState"> = hostStores.get(hostId),
): void {
  if (hostId === LOCAL_HOST_ID) return;
  const counts = activeRemoteThreadCountsByHost.get(hostId);
  if (counts) {
    const nextCount = (counts.get(threadId) ?? 1) - 1;
    if (nextCount <= 0) {
      counts.delete(threadId);
    } else {
      counts.set(threadId, nextCount);
    }
    if (counts.size === 0) {
      activeRemoteThreadCountsByHost.delete(hostId);
    }
  }

  touchRemoteThreadLru(hostId, threadId);
  trimRemoteHostThreadDetails(hostId, store);
}

function trimRemoteHostThreadDetails(hostId: HostId, store: Pick<HostStore, "getState">): void {
  const lru = remoteThreadDetailLruByHost.get(hostId);
  if (!lru || lru.size <= MAX_REMOTE_HOST_RETAINED_THREAD_DETAILS) {
    return;
  }

  const state = store.getState();
  const activeCounts = activeRemoteThreadCountsByHost.get(hostId);
  for (const candidateId of lru) {
    if (lru.size <= MAX_REMOTE_HOST_RETAINED_THREAD_DETAILS) {
      break;
    }
    if ((activeCounts?.get(candidateId) ?? 0) > 0) {
      continue;
    }
    if (isRemoteThreadDetailEvictionUnsafe(state, candidateId)) {
      continue;
    }
    lru.delete(candidateId);
    store.getState().evictThreadDetail(candidateId);
  }
  if (lru.size === 0) {
    remoteThreadDetailLruByHost.delete(hostId);
  }
}

// A thread that was still working when its view closed is kept past the cap; nothing else looks at
// it again once it settles, so an idle pass brings each host back under the cap.
registerIdleCacheReclaimer(() => {
  for (const hostId of remoteThreadDetailLruByHost.keys()) {
    const store = hostStores.peek(hostId);
    if (store) trimRemoteHostThreadDetails(hostId, store);
  }
});

export function clearRemoteHostThreadDetailTracking(hostId: HostId): void {
  activeRemoteThreadCountsByHost.delete(hostId);
  remoteThreadDetailLruByHost.delete(hostId);
}

function addBoundedSetEntry<T>(set: Set<T>, value: T, limit: number): void {
  if (set.has(value)) {
    set.delete(value);
  }
  while (set.size >= limit) {
    const oldest = set.values().next().value as T | undefined;
    if (oldest === undefined) break;
    set.delete(oldest);
  }
  set.add(value);
}

function shouldThrottleRemoteThreadEvent(
  event: OrchestrationEvent,
  immediatelyFlushedMessageIds: Set<string>,
): boolean {
  if (event.type === "thread.message-sent") {
    const payload = event.payload as
      | { streaming?: boolean; role?: string; messageId?: string }
      | undefined;
    if (!payload) {
      return false;
    }
    if (!payload.streaming) {
      if (typeof payload.messageId === "string") {
        immediatelyFlushedMessageIds.delete(payload.messageId);
      }
      return false;
    }
    if (typeof payload.messageId === "string") {
      if (!immediatelyFlushedMessageIds.has(payload.messageId)) {
        addBoundedSetEntry(
          immediatelyFlushedMessageIds,
          payload.messageId,
          IMMEDIATE_STREAM_MESSAGE_ID_LIMIT,
        );
        // Flush the opening delta of a streamed message immediately for first-token latency.
        return false;
      }
    }
    return true;
  }

  if (event.type === "thread.activity-appended") {
    const payload = event.payload as { activity?: { kind?: string } } | undefined;
    const kind = payload?.activity?.kind;
    if (kind === "approval.requested" || kind === "user-input.requested") {
      return false;
    }
    return true;
  }

  return false;
}

/** Returns a stop function that ends the host's stream for the thread. */
export function followHostThread(input: {
  readonly api: Pick<
    NativeApi["orchestration"],
    "onThreadEvent" | "onThreadStreamFailure" | "subscribeThread" | "unsubscribeThread"
  >;
  readonly store: Pick<HostStore, "getState">;
  readonly threadId: ThreadId;
  readonly flushDelayMs?: number;
  readonly onError?: (error: unknown) => void;
  /** Live events after they land in the store (not the snapshot), for cache refreshes. */
  readonly onEventsApplied?: (events: readonly OrchestrationEvent[]) => void;
  /** Asked on stop: the thread has one stream, and a view that opened meanwhile still needs it. */
  readonly streamIsShared?: () => boolean;
}): () => void {
  const { api, store, threadId } = input;
  const flushDelayMs = input.flushDelayMs ?? DEFAULT_REMOTE_STREAM_FLUSH_MS;
  let stopped = false;
  let appliedSequence: number | null = null;
  let pending: OrchestrationEvent[] = [];
  let queuedLiveEvents: OrchestrationEvent[] = [];
  let flushTimer: ReturnType<typeof setTimeout> | null = null;
  const immediatelyFlushedMessageIds = new Set<string>();

  const cancelFlushTimer = () => {
    if (flushTimer !== null) {
      clearTimeout(flushTimer);
      flushTimer = null;
    }
  };

  const applyImmediate = (events: readonly OrchestrationEvent[]) => {
    if (events.length === 0) return;
    const fresh = events.filter((event) => event.sequence > (appliedSequence ?? 0));
    if (fresh.length === 0) return;
    const coalesced = coalesceOrchestrationUiEvents(fresh);
    if (coalesced.length === 0) return;
    store.getState().applyOrchestrationEvents(coalesced);
    appliedSequence = fresh.at(-1)?.sequence ?? appliedSequence;
    input.onEventsApplied?.(coalesced);
  };

  const flushQueuedLiveEvents = () => {
    cancelFlushTimer();
    if (queuedLiveEvents.length === 0) return;
    const batch = queuedLiveEvents;
    queuedLiveEvents = [];
    applyImmediate(batch);
  };

  const enqueueOrApply = (
    events: readonly OrchestrationEvent[],
    options?: { readonly forceImmediate?: boolean },
  ) => {
    if (events.length === 0) return;
    if (appliedSequence === null) {
      pending.push(...events);
      if (pending.length > PENDING_EVENT_LIMIT) pending = pending.slice(-PENDING_EVENT_LIMIT);
      return;
    }

    if (options?.forceImmediate || flushDelayMs <= 0) {
      if (queuedLiveEvents.length > 0) {
        queuedLiveEvents.push(...events);
        flushQueuedLiveEvents();
      } else {
        applyImmediate(events);
      }
      return;
    }

    let shouldFlushNow = false;
    for (const event of events) {
      queuedLiveEvents.push(event);
      if (!shouldThrottleRemoteThreadEvent(event, immediatelyFlushedMessageIds)) {
        shouldFlushNow = true;
      }
    }

    if (shouldFlushNow) {
      flushQueuedLiveEvents();
      return;
    }

    if (flushTimer === null) {
      flushTimer = setTimeout(() => {
        flushTimer = null;
        if (!stopped) {
          flushQueuedLiveEvents();
        }
      }, flushDelayMs);
    }
  };

  const unsubscribe = api.onThreadEvent((item) => {
    if (stopped) return;
    if (item.kind === "snapshot") {
      if (item.snapshot.thread.id !== threadId) return;
      // Flush any buffered live deltas before applying the reconnect snapshot so
      // pre-snapshot deltas cannot be replayed on top of a re-based snapshot.
      flushQueuedLiveEvents();
      immediatelyFlushedMessageIds.clear();
      store
        .getState()
        .syncServerThreadDetailHotPath(
          item.snapshot.thread,
          item.snapshot.snapshotSequence,
          item.snapshot.historyRevisionSequence,
        );
      // A reconnect re-sends the snapshot; it replaces the detail and re-bases the fence.
      appliedSequence = item.snapshot.snapshotSequence;
      const buffered = pending;
      pending = [];
      enqueueOrApply(buffered, { forceImmediate: true });
      return;
    }
    const events = item.kind === "replay" ? item.events : [item.event];
    enqueueOrApply(
      events.filter((event) => String(event.aggregateId) === threadId),
      { forceImmediate: item.kind === "replay" },
    );
  });

  const unsubscribeFailure = api.onThreadStreamFailure?.((failure) => {
    if (stopped || failure.threadId !== threadId) return;
    input.onError?.(failure.error);
  });

  api.subscribeThread({ threadId }).catch((error: unknown) => {
    if (!stopped) input.onError?.(error);
  });

  return () => {
    if (stopped) return;
    flushQueuedLiveEvents();
    stopped = true;
    unsubscribeFailure?.();
    unsubscribe();
    if (input.streamIsShared?.()) return;
    void api.unsubscribeThread({ threadId }).catch(() => undefined);
  };
}

/**
 * Keeps a remote thread's detail current while the calling view is mounted. A host that goes
 * offline keeps the last detail in its store (read-only); the stream resumes on a new connection.
 */
export function useHostThreadDetail(hostId: HostId, threadId: ThreadId | null): void {
  const queryClient = useQueryClient();
  const live = useSyncExternalStore(
    hostStores.subscribe,
    () => hostStores.status(hostId).status === "live",
  );
  useEffect(() => {
    if (hostId === LOCAL_HOST_ID || threadId === null) return;
    retainRemoteHostThreadDetail(hostId, threadId);
    return () => {
      releaseRemoteHostThreadDetail(hostId, threadId);
    };
  }, [hostId, threadId]);
  useEffect(() => {
    if (hostId === LOCAL_HOST_ID || !live || threadId === null) return;
    const api = apiFor(hostId);
    if (!api) return;
    const store = hostStores.get(hostId);
    let disposed = false;
    let stopCurrent: (() => void) | null = null;
    const startFollow = () => {
      stopCurrent?.();
      stopCurrent = followHostThread({
        api: api.orchestration,
        store,
        threadId,
        onError: () => store.getState().markThreadDetailSyncFailed(threadId),
        // Same refresh as this computer's event router: an agent editing the host's files must
        // refresh the Explorer, open previews and git status (their keys start with the cwd).
        onEventsApplied: (events) => {
          const touchesFiles = events.some(
            (event) =>
              getProjectFileInvalidationThreadIdForEvent(event) !== null ||
              getTurnDiffInvalidationThreadIdForEvent(event) !== null,
          );
          const touchesGit = events.some(shouldInvalidateGitQueriesForEvent);
          if (!touchesFiles && !touchesGit) return;
          const cwd = resolveGitInvalidationCwdForThreadId(store.getState(), threadId);
          if (!cwd) return;
          if (touchesFiles) invalidateProjectFileQueriesForCwdsAfterActivity(queryClient, [cwd]);
          if (touchesGit || touchesFiles) refreshGitQueriesForCwdsAfterActivity(queryClient, [cwd]);
        },
      });
    };
    startFollow();
    const unregisterRetry = registerThreadDetailSyncRetry(
      async () => {
        if (disposed) return;
        store.getState().clearThreadDetailSyncFailure(threadId);
        startFollow();
      },
      { hostId, threadId },
    );
    return () => {
      disposed = true;
      unregisterRetry();
      stopCurrent?.();
      stopCurrent = null;
    };
  }, [hostId, threadId, live, queryClient]);
}
