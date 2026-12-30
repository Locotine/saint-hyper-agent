import {
  ThreadId,
  type OrchestrationThreadStreamFailure,
  type OrchestrationThreadStreamItem,
} from "@saint/contracts";
import { LOCAL_HOST_ID, sshHostId } from "@saint/shared/hostId";
import { QueryClient } from "@tanstack/react-query";
import { describe, expect, it, vi } from "vitest";

import { providerQueryKeys } from "../lib/providerReactQuery";
import { runIdleCacheReclaimers } from "../lib/rendererIdleCacheRegistry";
import { makeReadModelThread } from "../storeTestFixtures";
import { registerThreadDetailSyncRetry, retryThreadDetailSync } from "../threadDetailSyncRetry";
import { hostStores } from "./hostStores";
import {
  clearRemoteHostThreadDetailTracking,
  followHostThread,
  holdHostThreadDetail,
  MAX_REMOTE_HOST_RETAINED_THREAD_DETAILS,
  refreshQueriesForHostEvents,
  releaseRemoteHostThreadDetail,
  retainRemoteHostThreadDetail,
} from "./hostThreadDetail";

const apiForHost = vi.hoisted(() => ({ current: undefined as unknown }));
vi.mock("./hostScope", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./hostScope")>()),
  apiFor: () => apiForHost.current,
}));

const threadId = ThreadId.makeUnsafe("thread-1");

function setup() {
  let listener: ((item: OrchestrationThreadStreamItem) => void) | null = null;
  let failureListener: ((failure: OrchestrationThreadStreamFailure) => void) | null = null;
  const api = {
    onThreadEvent: vi.fn((next: (item: OrchestrationThreadStreamItem) => void) => {
      listener = next;
      return () => {
        listener = null;
      };
    }),
    onThreadStreamFailure: vi.fn((next: (failure: OrchestrationThreadStreamFailure) => void) => {
      failureListener = next;
      return () => {
        failureListener = null;
      };
    }),
    subscribeThread: vi.fn(async () => undefined),
    unsubscribeThread: vi.fn(async () => undefined),
  };
  const state = {
    syncServerThreadDetailHotPath: vi.fn(),
    applyOrchestrationEvents: vi.fn(),
    markThreadDetailSyncFailed: vi.fn(),
  };
  const store = { getState: () => state as never };
  const emit = (item: unknown) => listener?.(item as OrchestrationThreadStreamItem);
  const emitFailure = (failure: OrchestrationThreadStreamFailure) => failureListener?.(failure);
  const event = (sequence: number, aggregateId: string = threadId) => ({
    kind: "event",
    event: { sequence, aggregateId, type: "thread.message-sent" },
  });
  const snapshot = (snapshotSequence: number) => ({
    kind: "snapshot",
    snapshot: { thread: makeReadModelThread({ id: threadId }), snapshotSequence },
  });
  return {
    api,
    state,
    store,
    input: { api, store, threadId },
    emit,
    emitFailure,
    event,
    snapshot,
    listening: () => listener !== null,
    listeningFailures: () => failureListener !== null,
  };
}

const sequences = (mock: { mock: { calls: unknown[][] } }) =>
  mock.mock.calls.map((call) => (call[0] as Array<{ sequence: number }>).map((e) => e.sequence));

describe("followHostThread", () => {
  it("subscribes, holds events until the snapshot, then applies only newer ones", () => {
    const t = setup();
    followHostThread({ api: t.api, store: t.store, threadId });
    expect(t.api.subscribeThread).toHaveBeenCalledWith({ threadId });

    t.emit(t.event(4));
    t.emit(t.event(6));
    expect(t.state.applyOrchestrationEvents).not.toHaveBeenCalled();

    t.emit(t.snapshot(5));
    expect(t.state.syncServerThreadDetailHotPath).toHaveBeenCalledTimes(1);
    t.emit(t.event(6));
    t.emit(t.event(7));
    t.emit(t.event(8, "another-thread"));
    expect(sequences(t.state.applyOrchestrationEvents)).toEqual([[6], [7]]);
  });

  it("reports the live events it applied, so file caches can refresh", () => {
    const t = setup();
    const onEventsApplied = vi.fn();
    followHostThread({ api: t.api, store: t.store, threadId, onEventsApplied });
    t.emit(t.snapshot(5));
    t.emit(t.event(5));
    t.emit(t.event(6));
    expect(sequences(onEventsApplied)).toEqual([[6]]);
  });

  it("re-bases on the snapshot a reconnect sends", () => {
    const t = setup();
    followHostThread({ api: t.api, store: t.store, threadId });
    t.emit(t.snapshot(10));
    t.emit(t.event(11));
    t.emit(t.snapshot(3));
    t.emit(t.event(4));
    expect(sequences(t.state.applyOrchestrationEvents)).toEqual([[11], [4]]);
  });

  it("stops listening and ends the host stream", () => {
    const t = setup();
    const stop = followHostThread({ api: t.api, store: t.store, threadId });
    stop();
    stop();
    expect(t.listening()).toBe(false);
    expect(t.listeningFailures()).toBe(false);
    expect(t.api.unsubscribeThread).toHaveBeenCalledTimes(1);
  });

  describe("opening a thread again", () => {
    const opened = () => {
      const t = setup();
      const state = t.state as typeof t.state & { messageIdsByThreadId?: unknown };
      state.messageIdsByThreadId = { [threadId]: ["m1"] };
      const stop = followHostThread({ api: t.api, store: t.store, threadId });
      t.emit(t.snapshot(5));
      t.emit(t.event(6));
      return { ...t, state, stop, reopen: () => followHostThread(t.input) };
    };

    it("asks the host only for what happened since", () => {
      const t = opened();
      t.stop();
      t.reopen();
      expect(t.api.subscribeThread).toHaveBeenLastCalledWith({
        threadId,
        afterSequence: 6,
        batchReplay: true,
      });
      t.emit({ kind: "replay", events: [t.event(6).event, t.event(7).event] });
      expect(sequences(t.state.applyOrchestrationEvents)).toEqual([[6], [7]]);
    });

    it("asks for all of it once the stored messages were evicted or replaced", () => {
      const t = opened();
      t.stop();
      t.state.messageIdsByThreadId = { [threadId]: ["m1"] };
      t.reopen();
      expect(t.api.subscribeThread).toHaveBeenLastCalledWith({ threadId });
    });

    it("asks for all of it after the stream failed", () => {
      const t = opened();
      t.emitFailure({ threadId, code: "ORCHESTRATION_STREAM_OVERFLOW", error: new Error("lost") });
      t.stop();
      t.reopen();
      expect(t.api.subscribeThread).toHaveBeenLastCalledWith({ threadId });
    });
  });

  it("applies an event once when a replay repeats what still waits in the live queue", () => {
    vi.useFakeTimers();
    try {
      const t = setup();
      followHostThread(t.input);
      t.emit(t.snapshot(5));
      const activity = (sequence: number) => ({
        sequence,
        aggregateId: threadId,
        type: "thread.activity-appended",
        payload: { threadId, activity: { id: `a${sequence}`, kind: "tool.started" } },
      });
      t.emit({ kind: "event", event: activity(6) });
      t.emit({ kind: "replay", events: [activity(6), activity(7)] });
      expect(sequences(t.state.applyOrchestrationEvents)).toEqual([[6, 7]]);
    } finally {
      vi.useRealTimers();
    }
  });

  it("reports terminal thread stream failures for the matching thread only", () => {
    const t = setup();
    const onError = vi.fn();
    const stop = followHostThread({ api: t.api, store: t.store, threadId, onError });

    const otherError = new Error("other thread failed");
    t.emitFailure({
      threadId: ThreadId.makeUnsafe("thread-other"),
      code: "ORCHESTRATION_SNAPSHOT_STALLED",
      error: otherError,
    });
    expect(onError).not.toHaveBeenCalled();

    const matchingError = new Error("stalled");
    t.emitFailure({
      threadId,
      code: "ORCHESTRATION_SNAPSHOT_STALLED",
      error: matchingError,
    });
    expect(onError).toHaveBeenCalledTimes(1);
    expect(onError).toHaveBeenCalledWith(matchingError);

    stop();
    t.emitFailure({
      threadId,
      code: "ORCHESTRATION_STREAM_OVERFLOW",
      error: new Error("after stop"),
    });
    expect(onError).toHaveBeenCalledTimes(1);
  });

  it("flushes first streaming delta immediately and coalesces subsequent deltas over 100ms", () => {
    vi.useFakeTimers();
    try {
      const t = setup();
      const stop = followHostThread({ api: t.api, store: t.store, threadId });
      t.emit(t.snapshot(5));

      const streamDelta = (sequence: number, text: string, streaming = true) => ({
        kind: "event",
        event: {
          sequence,
          aggregateId: threadId,
          type: "thread.message-sent",
          payload: {
            threadId,
            messageId: "msg-1",
            turnId: "turn-1",
            role: "assistant",
            text,
            streaming,
            createdAt: "2026-04-05T10:00:00.000Z",
          },
        },
      });

      // Opening streaming delta flushes immediately for first-token latency.
      t.emit(streamDelta(6, "Hello"));
      expect(t.state.applyOrchestrationEvents).toHaveBeenCalledTimes(1);

      // Subsequent deltas within 100ms coalesce into a single reducer pass.
      t.emit(streamDelta(7, " "));
      t.emit(streamDelta(8, "world"));
      t.emit(streamDelta(9, "!"));
      expect(t.state.applyOrchestrationEvents).toHaveBeenCalledTimes(1);

      vi.advanceTimersByTime(100);
      expect(t.state.applyOrchestrationEvents).toHaveBeenCalledTimes(2);
      const secondBatch = t.state.applyOrchestrationEvents.mock.calls[1]![0] as Array<{
        sequence: number;
        payload: { text: string };
      }>;
      expect(secondBatch).toHaveLength(1);
      expect(secondBatch[0]!.sequence).toBe(9);
      expect(secondBatch[0]!.payload.text).toBe(" world!");

      stop();
    } finally {
      vi.useRealTimers();
    }
  });

  it("batches activity bursts and flushes buffered events before a reconnect snapshot or stop", () => {
    vi.useFakeTimers();
    try {
      const t = setup();
      const stop = followHostThread({ api: t.api, store: t.store, threadId });
      t.emit(t.snapshot(10));

      const activityEvent = (sequence: number, id: string) => ({
        kind: "event",
        event: {
          sequence,
          aggregateId: threadId,
          type: "thread.activity-appended",
          payload: {
            threadId,
            activity: { id, kind: "tool.started" },
          },
        },
      });

      t.emit(activityEvent(11, "a1"));
      t.emit(activityEvent(12, "a2"));
      expect(t.state.applyOrchestrationEvents).not.toHaveBeenCalled();

      // Reconnect snapshot flushes buffered deltas before rebasing sequence.
      t.emit(t.snapshot(3));
      expect(sequences(t.state.applyOrchestrationEvents)).toEqual([[11, 12]]);
      expect(t.state.syncServerThreadDetailHotPath).toHaveBeenCalledTimes(2);

      // Stop flushes any buffered events and cancels timers.
      t.emit(activityEvent(4, "a3"));
      expect(t.state.applyOrchestrationEvents).toHaveBeenCalledTimes(1);
      stop();
      expect(sequences(t.state.applyOrchestrationEvents)).toEqual([[11, 12], [4]]);
      vi.advanceTimersByTime(200);
      expect(t.state.applyOrchestrationEvents).toHaveBeenCalledTimes(2);
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("holdHostThreadDetail", () => {
  const hostId = sshHostId("e5f6a7b8");
  const queryClient = new QueryClient();

  it("shares one stream between holders and ends it with the last", () => {
    const t = setup();
    apiForHost.current = { orchestration: t.api };
    const releasePrewarm = holdHostThreadDetail(queryClient, hostId, threadId);
    const releaseView = holdHostThreadDetail(queryClient, hostId, threadId);
    expect(t.api.subscribeThread).toHaveBeenCalledTimes(1);
    releasePrewarm();
    releasePrewarm();
    expect(t.api.unsubscribeThread).not.toHaveBeenCalled();
    releaseView();
    expect(t.api.unsubscribeThread).toHaveBeenCalledTimes(1);
  });

  it("starts over on a new connection, and an old holder does not end that stream", () => {
    const before = setup();
    apiForHost.current = { orchestration: before.api };
    const releaseOld = holdHostThreadDetail(queryClient, hostId, threadId);
    const after = setup();
    apiForHost.current = { orchestration: after.api };
    const releaseNew = holdHostThreadDetail(queryClient, hostId, threadId);
    expect(after.api.subscribeThread).toHaveBeenCalledWith({ threadId });
    releaseOld();
    expect(after.api.unsubscribeThread).not.toHaveBeenCalled();
    releaseNew();
    expect(after.api.unsubscribeThread).toHaveBeenCalledTimes(1);
  });

  it("tries again when a chat is opened after loading it ahead failed", () => {
    const t = setup();
    apiForHost.current = { orchestration: t.api };
    const releasePrewarm = holdHostThreadDetail(queryClient, hostId, threadId);
    t.emitFailure({
      threadId,
      code: "ORCHESTRATION_SNAPSHOT_STALLED",
      error: new Error("stalled"),
    });
    const releaseView = holdHostThreadDetail(queryClient, hostId, threadId);
    expect(t.api.subscribeThread).toHaveBeenCalledTimes(2);
    releasePrewarm();
    releaseView();
  });
});

describe("retryThreadDetailSync host routing", () => {
  it("routes remote retries to the matching (hostId, threadId) without invoking local retry", async () => {
    const localRetry = vi.fn(async () => undefined);
    const remoteRetry = vi.fn(async () => undefined);
    const remoteHostId = sshHostId("a1b2c3d4");

    const unregisterLocal = registerThreadDetailSyncRetry(localRetry);
    const unregisterRemote = registerThreadDetailSyncRetry(remoteRetry, {
      hostId: remoteHostId,
      threadId,
    });

    try {
      await retryThreadDetailSync(threadId, remoteHostId);
      expect(remoteRetry).toHaveBeenCalledTimes(1);
      expect(remoteRetry).toHaveBeenCalledWith(threadId);
      expect(localRetry).not.toHaveBeenCalled();

      await retryThreadDetailSync(threadId, LOCAL_HOST_ID);
      expect(localRetry).toHaveBeenCalledTimes(1);
      expect(localRetry).toHaveBeenCalledWith(threadId);
    } finally {
      unregisterRemote();
      unregisterLocal();
    }
  });
});

describe("remote host thread detail LRU eviction", () => {
  it("evicts oldest idle detached remote thread details past capacity while keeping active and running ones", () => {
    const remoteHostId = sshHostId("c3d4e5f6");
    clearRemoteHostThreadDetailTracking(remoteHostId);
    const evicted: ThreadId[] = [];
    const activeThread = ThreadId.makeUnsafe("remote-active");
    const runningThread = ThreadId.makeUnsafe("remote-running");
    const store = {
      getState: () =>
        ({
          sidebarThreadSummaryById: {
            [runningThread]: {
              id: runningThread,
              hasPendingApprovals: false,
              hasPendingUserInput: false,
              hasActionableProposedPlan: false,
              hasLiveTailWork: true,
              latestTurn: null,
              session: null,
            },
          },
          threadSessionById: {},
          threadTurnStateById: {},
          evictThreadDetail: (id: ThreadId) => {
            evicted.push(id);
          },
        }) as never,
    };

    try {
      // Keep one active (mounted) and one running (detached) thread.
      retainRemoteHostThreadDetail(remoteHostId, activeThread);
      retainRemoteHostThreadDetail(remoteHostId, runningThread);
      releaseRemoteHostThreadDetail(remoteHostId, runningThread, store);

      for (let index = 0; index < MAX_REMOTE_HOST_RETAINED_THREAD_DETAILS + 2; index += 1) {
        const id = ThreadId.makeUnsafe(`remote-idle-${index}`);
        retainRemoteHostThreadDetail(remoteHostId, id);
        releaseRemoteHostThreadDetail(remoteHostId, id, store);
      }

      expect(evicted).toEqual([
        ThreadId.makeUnsafe("remote-idle-0"),
        ThreadId.makeUnsafe("remote-idle-1"),
        ThreadId.makeUnsafe("remote-idle-2"),
        ThreadId.makeUnsafe("remote-idle-3"),
      ]);
      expect(evicted).not.toContain(activeThread);
      expect(evicted).not.toContain(runningThread);
    } finally {
      clearRemoteHostThreadDetailTracking(remoteHostId);
    }
  });

  it("brings a host back under its cap on an idle pass once kept threads settle", () => {
    const remoteHostId = sshHostId("d4e5f6a7");
    const store = hostStores.get(remoteHostId);
    const ids = Array.from({ length: MAX_REMOTE_HOST_RETAINED_THREAD_DETAILS + 2 }, (_, index) =>
      ThreadId.makeUnsafe(`remote-busy-${index}`),
    );
    const running = { orchestrationStatus: "running" } as never;
    store.setState({
      threadSessionById: Object.fromEntries(ids.map((id) => [id, running])),
      messageIdsByThreadId: Object.fromEntries(ids.map((id) => [id, []])),
    });
    const kept = () => ids.filter((id) => store.getState().messageIdsByThreadId?.[id]);
    try {
      for (const id of ids) {
        retainRemoteHostThreadDetail(remoteHostId, id);
        releaseRemoteHostThreadDetail(remoteHostId, id);
      }
      runIdleCacheReclaimers({ force: true });
      expect(kept()).toEqual(ids);

      store.setState({ threadSessionById: {} });
      runIdleCacheReclaimers({ force: true });
      expect(kept()).toEqual(ids.slice(2));
    } finally {
      clearRemoteHostThreadDetailTracking(remoteHostId);
      hostStores.remove(remoteHostId);
    }
  });
});

describe("refreshQueriesForHostEvents", () => {
  const applied = (events: unknown[]) => {
    const queryClient = new QueryClient();
    const invalidate = vi.spyOn(queryClient, "invalidateQueries").mockResolvedValue(undefined);
    refreshQueriesForHostEvents(
      queryClient,
      hostStores.get(sshHostId("a1b2c3d4")).getState(),
      ThreadId.makeUnsafe("thread-1"),
      events as never,
    );
    return invalidate.mock.calls.map(([filters]) => JSON.stringify(filters?.queryKey));
  };

  it("refreshes a host chat's checkpoint diffs and Output list after a turn", () => {
    const keys = applied([
      { type: "thread.turn-diff-completed", payload: { threadId: "thread-1" } },
    ]);
    expect(keys).toContainEqual(expect.stringContaining('"checkpointDiff","thread-1"'));
    expect(keys).toContainEqual(expect.stringContaining('"studioThreadOutputs","thread-1"'));
  });

  it("drops every checkpoint diff after a revert", () => {
    const keys = applied([{ type: "thread.reverted", payload: { threadId: "thread-1" } }]);
    expect(keys).toContain(JSON.stringify(providerQueryKeys.all));
  });
});
