// FILE: hostThreadDetail.ts
// Purpose: Streams one remote host thread's detail (messages, activities, session) into that
//          host's store while a view shows it. This computer's threads keep EventRouter's lease
//          machinery; a remote thread has one stream on the host's transport, shared by every
//          view of it. Opening a thread whose detail is still in the store asks the host only for
//          what happened since; a new connection starts over with a snapshot.
// Layer: Web host connections
// Exports: followHostThread, holdHostThreadDetail, useHostThreadDetail

import type { NativeApi, OrchestrationEvent, ThreadId } from "@saint/contracts";
import { LOCAL_HOST_ID, scopeThread, type HostId, type ScopedThreadId } from "@saint/shared/hostId";
import { useQueryClient, type QueryClient } from "@tanstack/react-query";
import { useEffect, useSyncExternalStore } from "react";

import { refreshGitQueriesForCwdsAfterActivity } from "../lib/gitReactQuery";
import { invalidateProjectFileQueriesForCwdsAfterActivity } from "../lib/projectReactQuery";
import { providerQueryKeys } from "../lib/providerReactQuery";
import { registerIdleCacheReclaimer } from "../lib/rendererIdleCacheRegistry";
import { serverQueryKeys } from "../lib/serverReactQuery";
import { coalesceOrchestrationUiEvents } from "../orchestrationEventCoalescing";
import { flushBackgroundShellUpdates } from "../routes/-backgroundShellBatch";
import {
  getProjectFileInvalidationThreadIdForEvent,
  getStudioOutputInvalidationThreadIdForEvent,
  getTurnDiffInvalidationThreadIdForEvent,
  invalidateFinalizedTurnDiffQueries,
  resolveGitInvalidationCwdForThreadId,
  shouldInvalidateGitQueriesForEvent,
  shouldInvalidateProviderQueriesForEvent,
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

type HostThreadStreamApi = Pick<
  NativeApi["orchestration"],
  "onThreadEvent" | "onThreadStreamFailure" | "subscribeThread" | "unsubscribeThread"
>;

/**
 * How far the detail in a host's store is known to be complete. Kept per connection: sequences mean
 * nothing on another server, and a reconnect may reach one. `messageIds` is the stored list the
 * sequence vouches for, so detail that was evicted, pruned or replaced since never resumes.
 */
interface HostThreadResumePoint {
  readonly sequence: number;
  readonly messageIds: readonly unknown[];
}
const resumePointsByApi = new WeakMap<HostThreadStreamApi, Map<ThreadId, HostThreadResumePoint>>();

function resumePointsFor(api: HostThreadStreamApi): Map<ThreadId, HostThreadResumePoint> {
  let points = resumePointsByApi.get(api);
  if (!points) {
    points = new Map();
    resumePointsByApi.set(api, points);
  }
  return points;
}

/** Returns a stop function that ends the host's stream for the thread. */
export function followHostThread(input: {
  readonly api: HostThreadStreamApi;
  readonly store: Pick<HostStore, "getState">;
  readonly threadId: ThreadId;
  readonly flushDelayMs?: number;
  readonly onError?: (error: unknown) => void;
  /** Live events after they land in the store (not the snapshot), for cache refreshes. */
  readonly onEventsApplied?: (events: readonly OrchestrationEvent[]) => void;
}): () => void {
  const { api, store, threadId } = input;
  const flushDelayMs = input.flushDelayMs ?? DEFAULT_REMOTE_STREAM_FLUSH_MS;
  let stopped = false;
  const resumePoints = resumePointsFor(api);
  const storedMessageIds = () => store.getState().messageIdsByThreadId?.[threadId];
  const resumePoint = resumePoints.get(threadId);
  const resumes = resumePoint !== undefined && resumePoint.messageIds === storedMessageIds();
  let appliedSequence: number | null = resumes ? resumePoint.sequence : null;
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

  const advanceTo = (sequence: number) => {
    appliedSequence = sequence;
    const messageIds = storedMessageIds();
    if (messageIds) resumePoints.set(threadId, { sequence, messageIds });
    else resumePoints.delete(threadId);
  };

  const applyImmediate = (events: readonly OrchestrationEvent[]) => {
    if (events.length === 0) return;
    // A replay can repeat events that still wait in the live queue, so the fence moves with each.
    let fence = appliedSequence ?? 0;
    const fresh = events.filter((event) => {
      if (event.sequence <= fence) return false;
      fence = event.sequence;
      return true;
    });
    if (fresh.length === 0) return;
    const coalesced = coalesceOrchestrationUiEvents(fresh);
    if (coalesced.length === 0) return;
    store.getState().applyOrchestrationEvents(coalesced);
    advanceTo(fence);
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
      advanceTo(item.snapshot.snapshotSequence);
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

  const fail = (error: unknown) => {
    // Whatever went wrong, the next start asks for the whole thread.
    resumePoints.delete(threadId);
    input.onError?.(error);
  };
  const unsubscribeFailure = api.onThreadStreamFailure?.((failure) => {
    if (stopped || failure.threadId !== threadId) return;
    fail(failure.error);
  });

  api
    .subscribeThread(
      resumes ? { threadId, afterSequence: resumePoint.sequence, batchReplay: true } : { threadId },
    )
    .catch((error: unknown) => {
      if (!stopped) fail(error);
    });

  return () => {
    if (stopped) return;
    flushQueuedLiveEvents();
    stopped = true;
    unsubscribeFailure?.();
    unsubscribe();
    void api.unsubscribeThread({ threadId }).catch(() => undefined);
  };
}

/**
 * Same refresh as this computer's event router: an agent editing the host's files must refresh the
 * Explorer, open previews and git status (their keys start with the cwd), a finished turn its
 * checkpoint diffs, and a new Studio file the Output list.
 */
export function refreshQueriesForHostEvents(
  queryClient: QueryClient,
  state: AppState,
  threadId: ThreadId,
  events: readonly OrchestrationEvent[],
): void {
  if (events.some((event) => getStudioOutputInvalidationThreadIdForEvent(event) !== null)) {
    void queryClient.invalidateQueries({
      queryKey: serverQueryKeys.studioThreadOutputs(threadId),
    });
  }
  if (events.some(shouldInvalidateProviderQueriesForEvent)) {
    void queryClient.invalidateQueries({ queryKey: providerQueryKeys.all });
  } else if (events.some((event) => getTurnDiffInvalidationThreadIdForEvent(event) !== null)) {
    invalidateFinalizedTurnDiffQueries(queryClient, state, [threadId]);
  }
  const touchesFiles = events.some(
    (event) =>
      getProjectFileInvalidationThreadIdForEvent(event) !== null ||
      getTurnDiffInvalidationThreadIdForEvent(event) !== null,
  );
  const touchesGit = events.some(shouldInvalidateGitQueriesForEvent);
  if (!touchesFiles && !touchesGit) return;
  const cwd = resolveGitInvalidationCwdForThreadId(state, threadId);
  if (!cwd) return;
  if (touchesFiles) invalidateProjectFileQueriesForCwdsAfterActivity(queryClient, [cwd]);
  if (touchesGit || touchesFiles) refreshGitQueriesForCwdsAfterActivity(queryClient, [cwd]);
}

interface HeldHostThread {
  readonly api: HostThreadStreamApi;
  holders: number;
  failed: boolean;
  readonly restart: () => void;
  readonly stop: () => void;
}
const heldHostThreads = new Map<ScopedThreadId, HeldHostThread>();

function startHeldHostThread(
  queryClient: QueryClient,
  hostId: HostId,
  threadId: ThreadId,
  api: HostThreadStreamApi,
): HeldHostThread {
  const store = hostStores.get(hostId);
  const follow = () =>
    followHostThread({
      api,
      store,
      threadId,
      onError: () => {
        held.failed = true;
        store.getState().markThreadDetailSyncFailed(threadId);
      },
      onEventsApplied: (events) =>
        refreshQueriesForHostEvents(queryClient, store.getState(), threadId, events),
    });
  let stopCurrent = () => {};
  const held: HeldHostThread = {
    api,
    holders: 0,
    failed: false,
    restart: () => {
      stopCurrent();
      held.failed = false;
      store.getState().clearThreadDetailSyncFailure(threadId);
      stopCurrent = follow();
    },
    stop: () => {
      unregisterRetry();
      stopCurrent();
    },
  };
  const unregisterRetry = registerThreadDetailSyncRetry(async () => held.restart(), {
    hostId,
    threadId,
  });
  stopCurrent = follow();
  return held;
}

/**
 * Streams a remote thread into its host's store until the returned release runs. Every holder of a
 * thread shares one stream, so a chat opened while it is being loaded ahead neither downloads it
 * twice nor loses its stream when the other holder lets go.
 */
export function holdHostThreadDetail(
  queryClient: QueryClient,
  hostId: HostId,
  threadId: ThreadId,
): () => void {
  const api = hostId === LOCAL_HOST_ID ? undefined : apiFor(hostId)?.orchestration;
  if (!api) return () => {};
  const key = scopeThread(hostId, threadId);
  let held = heldHostThreads.get(key);
  if (held && held.api !== api) {
    // The host reconnected: that stream died with its connection.
    held.stop();
    held = undefined;
  }
  if (!held) {
    held = startHeldHostThread(queryClient, hostId, threadId, api);
    heldHostThreads.set(key, held);
  } else if (held.failed) {
    held.restart();
  }
  const current = held;
  current.holders += 1;
  let released = false;
  return () => {
    if (released) return;
    released = true;
    current.holders -= 1;
    if (current.holders > 0 || heldHostThreads.get(key) !== current) return;
    heldHostThreads.delete(key);
    current.stop();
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
    if (!live || threadId === null) return;
    return holdHostThreadDetail(queryClient, hostId, threadId);
  }, [hostId, threadId, live, queryClient]);
}
