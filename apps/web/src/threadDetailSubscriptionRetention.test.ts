import { afterEach, describe, expect, it, vi } from "vitest";
import { ThreadId, TurnId, WS_STREAM_LIMITS } from "@saint/contracts";
import { runIdleCacheReclaimers } from "./lib/rendererIdleCacheRegistry";
import { useStore } from "./store";
import {
  MAX_CACHED_THREAD_DETAIL_SUBSCRIPTIONS,
  THREAD_DETAIL_RETENTION_EVICTION_MS,
  getRetainedThreadDetailIdsSnapshot,
  isThreadDetailRetained,
  resetRetainedThreadDetailSubscriptionsForTests,
  resolveThreadDetailSubscriptionLeaseIds,
  retainThreadDetailSubscription,
  setRetainedThreadDetailByteBudgetForTests,
  setVisibleThreadDetailIds,
  shouldReconcileThreadDetailRetention,
  subscribeThreadDetailEvictions,
} from "./threadDetailSubscriptionRetention";

describe("threadDetailSubscriptionRetention", () => {
  const initialStoreState = useStore.getState();

  const registerIdleSidebarThread = (threadId: ThreadId) => {
    useStore.setState({
      sidebarThreadSummaryById: {
        ...useStore.getState().sidebarThreadSummaryById,
        [threadId]: {
          id: threadId,
          projectId: "project-1" as never,
          title: "Idle thread",
          modelSelection: { provider: "codex", model: "gpt-5.4" },
          interactionMode: "default",
          envMode: "local",
          branch: null,
          worktreePath: null,
          session: null,
          createdAt: "2026-01-01T00:00:00.000Z",
          archivedAt: null,
          updatedAt: "2026-01-01T00:00:00.000Z",
          latestTurn: null,
          latestUserMessageAt: null,
          hasPendingApprovals: false,
          hasPendingUserInput: false,
          hasActionableProposedPlan: false,
          hasLiveTailWork: false,
          pendingBackgroundWorkCount: 0,
        },
      },
    });
  };

  afterEach(() => {
    vi.useRealTimers();
    resetRetainedThreadDetailSubscriptionsForTests();
    useStore.setState(initialStoreState);
  });

  it("retains a thread while any caller still holds a retain handle", () => {
    const threadId = ThreadId.makeUnsafe("thread-1");

    const releaseOne = retainThreadDetailSubscription(threadId);
    const releaseTwo = retainThreadDetailSubscription(threadId);

    expect(getRetainedThreadDetailIdsSnapshot()).toEqual([threadId]);

    releaseOne();
    expect(getRetainedThreadDetailIdsSnapshot()).toEqual([threadId]);

    releaseTwo();
    expect(getRetainedThreadDetailIdsSnapshot()).toEqual([threadId]);
  });

  it("makes each retain handle idempotent so one caller cannot release another lease", () => {
    vi.useFakeTimers();
    const threadId = ThreadId.makeUnsafe("thread-idempotent");
    const releaseOne = retainThreadDetailSubscription(threadId);
    const releaseTwo = retainThreadDetailSubscription(threadId);

    releaseOne();
    releaseOne();
    vi.advanceTimersByTime(15 * 60 * 1000);
    expect(getRetainedThreadDetailIdsSnapshot()).toEqual([threadId]);

    releaseTwo();
    vi.advanceTimersByTime(15 * 60 * 1000);
    expect(getRetainedThreadDetailIdsSnapshot()).toEqual([]);
  });

  it("evicts a released thread after the retention timeout", () => {
    vi.useFakeTimers();
    const threadId = ThreadId.makeUnsafe("thread-2");

    const release = retainThreadDetailSubscription(threadId);
    release();

    expect(getRetainedThreadDetailIdsSnapshot()).toEqual([threadId]);

    vi.advanceTimersByTime(15 * 60 * 1000);

    expect(getRetainedThreadDetailIdsSnapshot()).toEqual([]);
  });

  it("cancels eviction when a thread is retained again before timeout", () => {
    vi.useFakeTimers();
    const threadId = ThreadId.makeUnsafe("thread-3");

    const firstRelease = retainThreadDetailSubscription(threadId);
    firstRelease();
    vi.advanceTimersByTime(15 * 60 * 1000 - 1);

    const secondRelease = retainThreadDetailSubscription(threadId);
    vi.advanceTimersByTime(1);

    expect(getRetainedThreadDetailIdsSnapshot()).toEqual([threadId]);

    secondRelease();
    vi.advanceTimersByTime(15 * 60 * 1000);

    expect(getRetainedThreadDetailIdsSnapshot()).toEqual([]);
  });

  it("does not postpone idle eviction when unrelated store state changes", () => {
    vi.useFakeTimers();
    const threadId = ThreadId.makeUnsafe("thread-stable-deadline");
    const release = retainThreadDetailSubscription(threadId);
    release();

    vi.advanceTimersByTime(14 * 60 * 1000);
    useStore.setState({ threadsHydrated: !useStore.getState().threadsHydrated });
    vi.advanceTimersByTime(60 * 1000);

    expect(getRetainedThreadDetailIdsSnapshot()).toEqual([]);
  });

  it("skips retention scans for message-only streaming updates", () => {
    const previous = useStore.getState();
    const current = {
      ...previous,
      messageByThreadId: { ...previous.messageByThreadId },
    };

    expect(shouldReconcileThreadDetailRetention(current, previous)).toBe(false);
    expect(
      shouldReconcileThreadDetailRetention(
        { ...current, threadSessionById: { ...current.threadSessionById } },
        previous,
      ),
    ).toBe(true);
  });

  it("skips retention scans for updatedAt-only threadShellById streaming updates while reconciling shell removal", () => {
    const threadId = ThreadId.makeUnsafe("thread-shell-updated-at");
    const release = retainThreadDetailSubscription(threadId);
    try {
      const baseShell = {
        id: threadId,
        projectId: "project-1" as never,
        title: "Streaming thread",
        updatedAt: "2026-01-01T00:00:00.000Z",
      } as never;
      const previous = {
        ...useStore.getState(),
        threadShellById: {
          ...useStore.getState().threadShellById,
          [threadId]: baseShell,
        },
      };
      const updatedAtOnly = {
        ...previous,
        threadShellById: {
          ...previous.threadShellById,
          [threadId]: { ...(baseShell as object), updatedAt: "2026-01-01T00:00:05.000Z" } as never,
        },
      };
      expect(shouldReconcileThreadDetailRetention(updatedAtOnly, previous)).toBe(false);

      const shellRemoved = {
        ...previous,
        threadShellById: { ...useStore.getState().threadShellById },
      };
      expect(shouldReconcileThreadDetailRetention(shellRemoved, previous)).toBe(true);
    } finally {
      release();
    }
  });

  it("keeps non-idle threads retained past the idle timeout until they settle", () => {
    vi.useFakeTimers();
    const threadId = ThreadId.makeUnsafe("thread-busy");

    useStore.setState({
      ...useStore.getState(),
      sidebarThreadSummaryById: {
        ...useStore.getState().sidebarThreadSummaryById,
        [threadId]: {
          id: threadId,
          projectId: "project-1" as never,
          title: "Busy thread",
          modelSelection: { provider: "codex", model: "gpt-5.4" },
          interactionMode: "default",
          envMode: "local",
          branch: null,
          worktreePath: null,
          session: null,
          createdAt: "2026-01-01T00:00:00.000Z",
          archivedAt: null,
          updatedAt: "2026-01-01T00:00:00.000Z",
          latestTurn: null,
          latestUserMessageAt: null,
          hasPendingApprovals: false,
          hasPendingUserInput: false,
          hasActionableProposedPlan: false,
          hasLiveTailWork: true,
          pendingBackgroundWorkCount: 0,
        },
      },
    });

    const release = retainThreadDetailSubscription(threadId);
    release();
    vi.advanceTimersByTime(15 * 60 * 1000);

    expect(getRetainedThreadDetailIdsSnapshot()).toEqual([threadId]);

    useStore.setState({
      ...useStore.getState(),
      sidebarThreadSummaryById: {
        ...useStore.getState().sidebarThreadSummaryById,
        [threadId]: {
          ...useStore.getState().sidebarThreadSummaryById[threadId]!,
          hasLiveTailWork: false,
        },
      },
    });

    vi.advanceTimersByTime(15 * 60 * 1000);

    expect(getRetainedThreadDetailIdsSnapshot()).toEqual([]);
  });

  it("evicts idle threads that still show an unimplemented plan, keeping the sidebar flag", () => {
    const threadIds = Array.from(
      { length: MAX_CACHED_THREAD_DETAIL_SUBSCRIPTIONS + 5 },
      (_, index) => ThreadId.makeUnsafe(`thread-plan-${index}`),
    );
    for (const threadId of threadIds) {
      registerIdleSidebarThread(threadId);
      const summaries = useStore.getState().sidebarThreadSummaryById;
      useStore.setState({
        sidebarThreadSummaryById: {
          ...summaries,
          [threadId]: { ...summaries[threadId]!, hasActionableProposedPlan: true },
        },
      });
      retainThreadDetailSubscription(threadId)();
    }

    expect(getRetainedThreadDetailIdsSnapshot()).toHaveLength(
      MAX_CACHED_THREAD_DETAIL_SUBSCRIPTIONS,
    );
    expect(getRetainedThreadDetailIdsSnapshot()).not.toContain(threadIds[0]);
    expect(
      useStore.getState().sidebarThreadSummaryById[threadIds[0]!]?.hasActionableProposedPlan,
    ).toBe(true);
  });

  it("pins a plan implementation only until its turn starts", () => {
    vi.useFakeTimers();
    const threadId = ThreadId.makeUnsafe("thread-plan-turn");
    const plan = { threadId, planId: "plan-1" as never };
    registerIdleSidebarThread(threadId);
    useStore.setState({
      threadTurnStateById: {
        [threadId]: { latestTurn: null, pendingSourceProposedPlan: plan },
      },
    });
    retainThreadDetailSubscription(threadId)();
    vi.advanceTimersByTime(THREAD_DETAIL_RETENTION_EVICTION_MS);
    expect(getRetainedThreadDetailIdsSnapshot()).toEqual([threadId]);

    useStore.setState({
      threadTurnStateById: {
        [threadId]: {
          latestTurn: {
            turnId: "turn-1" as never,
            state: "completed",
            requestedAt: "2026-01-01T00:00:00.000Z",
            startedAt: "2026-01-01T00:00:00.000Z",
            completedAt: "2026-01-01T00:01:00.000Z",
            assistantMessageId: null,
            sourceProposedPlan: { ...plan },
          },
          pendingSourceProposedPlan: plan,
        },
      },
    });
    vi.advanceTimersByTime(THREAD_DETAIL_RETENTION_EVICTION_MS);
    expect(getRetainedThreadDetailIdsSnapshot()).toEqual([]);
  });

  it("bounds the idle cache size", () => {
    vi.useFakeTimers();

    const releases = Array.from({ length: 40 }, (_, index) =>
      retainThreadDetailSubscription(ThreadId.makeUnsafe(`thread-${index}`)),
    );

    for (const release of releases) {
      release();
    }

    expect(getRetainedThreadDetailIdsSnapshot().length).toBeLessThanOrEqual(
      MAX_CACHED_THREAD_DETAIL_SUBSCRIPTIONS,
    );
  });

  it("never evicts a visible thread, even when the cache is over capacity", () => {
    const visibleThreadId = ThreadId.makeUnsafe("thread-visible");
    setVisibleThreadDetailIds([visibleThreadId]);

    retainThreadDetailSubscription(visibleThreadId)();
    const releases = Array.from(
      { length: MAX_CACHED_THREAD_DETAIL_SUBSCRIPTIONS + 10 },
      (_, index) => retainThreadDetailSubscription(ThreadId.makeUnsafe(`thread-idle-${index}`)),
    );
    for (const release of releases) {
      release();
    }

    expect(getRetainedThreadDetailIdsSnapshot()).toContain(visibleThreadId);
  });

  it("evicts released terminal detail without a shell row or sidebar summary", () => {
    vi.useFakeTimers();
    const threadId = ThreadId.makeUnsafe("thread-subagent-child");
    useStore.setState({
      messageIdsByThreadId: { [threadId]: [] },
      messageByThreadId: { [threadId]: {} },
      threadSessionById: {
        [threadId]: {
          provider: "claudeAgent",
          status: "ready",
          createdAt: "2026-01-01T00:00:00.000Z",
          updatedAt: "2026-01-01T00:01:00.000Z",
          orchestrationStatus: "ready",
        },
      },
    });

    const release = retainThreadDetailSubscription(threadId);
    release();
    vi.advanceTimersByTime(15 * 60 * 1000);

    expect(getRetainedThreadDetailIdsSnapshot()).toEqual([]);
    expect(useStore.getState().messageByThreadId?.[threadId]).toBeUndefined();
  });

  it("keeps a released hidden subagent while its normalized turn is still running", () => {
    vi.useFakeTimers();
    const threadId = ThreadId.makeUnsafe("thread-running-subagent-child");
    useStore.setState({
      messageIdsByThreadId: { [threadId]: [] },
      messageByThreadId: { [threadId]: {} },
      threadSessionById: {
        [threadId]: {
          provider: "claudeAgent",
          status: "running",
          activeTurnId: TurnId.makeUnsafe("turn-running"),
          createdAt: "2026-01-01T00:00:00.000Z",
          updatedAt: "2026-01-01T00:01:00.000Z",
          orchestrationStatus: "running",
        },
      },
    });

    const release = retainThreadDetailSubscription(threadId);
    release();
    vi.advanceTimersByTime(15 * 60 * 1000);

    expect(getRetainedThreadDetailIdsSnapshot()).toEqual([threadId]);
    expect(useStore.getState().messageByThreadId?.[threadId]).toBeDefined();
  });

  it("bounds released hidden terminal subagent detail", () => {
    const releases = Array.from(
      { length: MAX_CACHED_THREAD_DETAIL_SUBSCRIPTIONS + 10 },
      (_, index) => {
        const threadId = ThreadId.makeUnsafe(`thread-terminal-subagent-${index}`);
        useStore.setState({
          messageIdsByThreadId: {
            ...useStore.getState().messageIdsByThreadId,
            [threadId]: [],
          },
          messageByThreadId: {
            ...useStore.getState().messageByThreadId,
            [threadId]: {},
          },
          threadSessionById: {
            ...useStore.getState().threadSessionById,
            [threadId]: {
              provider: "claudeAgent",
              status: "ready",
              createdAt: "2026-01-01T00:00:00.000Z",
              updatedAt: "2026-01-01T00:01:00.000Z",
              orchestrationStatus: "ready",
            },
          },
        });
        return retainThreadDetailSubscription(threadId);
      },
    );

    for (const release of releases) {
      release();
    }

    expect(getRetainedThreadDetailIdsSnapshot().length).toBeLessThanOrEqual(
      MAX_CACHED_THREAD_DETAIL_SUBSCRIPTIONS,
    );
  });

  it("prioritizes visible leases and stays within connection admission", () => {
    const visible = [ThreadId.makeUnsafe("visible-1"), ThreadId.makeUnsafe("visible-2")];
    const retained = Array.from({ length: WS_STREAM_LIMITS.threadPerClient }, (_, index) =>
      ThreadId.makeUnsafe(`retained-${index}`),
    );

    expect(
      resolveThreadDetailSubscriptionLeaseIds({
        visibleThreadIds: visible,
        retainedThreadIds: retained,
        serverThreadIds: new Set(retained),
      }),
    ).toEqual([
      ...visible,
      ...retained.slice(0, WS_STREAM_LIMITS.threadPerClient - visible.length),
    ]);
  });

  it("leases retained threads with live work before idle ones", () => {
    const visible = ThreadId.makeUnsafe("visible-live-priority");
    const idle = Array.from({ length: WS_STREAM_LIMITS.threadPerClient }, (_, index) =>
      ThreadId.makeUnsafe(`idle-${index}`),
    );
    const running = ThreadId.makeUnsafe("running-background");
    const awaitingApproval = ThreadId.makeUnsafe("awaiting-approval-background");
    for (const threadId of [...idle, running, awaitingApproval]) {
      registerIdleSidebarThread(threadId);
    }
    const summaries = useStore.getState().sidebarThreadSummaryById;
    useStore.setState({
      sidebarThreadSummaryById: {
        ...summaries,
        [running]: {
          ...summaries[running]!,
          latestTurn: {
            turnId: TurnId.makeUnsafe("turn-background"),
            state: "running",
            requestedAt: "2026-01-01T00:00:00.000Z",
            startedAt: "2026-01-01T00:00:00.000Z",
            completedAt: null,
            assistantMessageId: null,
          },
        },
        [awaitingApproval]: { ...summaries[awaitingApproval]!, hasPendingApprovals: true },
      },
    });
    // Insertion order would hand every remaining slot to idle threads first.
    const retained = [...idle, running, awaitingApproval];

    expect(
      resolveThreadDetailSubscriptionLeaseIds({
        visibleThreadIds: [visible],
        retainedThreadIds: retained,
        serverThreadIds: new Set(retained),
      }),
    ).toEqual([
      visible,
      running,
      awaitingApproval,
      ...idle.slice(0, WS_STREAM_LIMITS.threadPerClient - 3),
    ]);
  });

  it("does not keep hidden side chats subscribed through cache retention", () => {
    const visibleSidechat = ThreadId.makeUnsafe("sidechat-visible");
    const hiddenSidechat = ThreadId.makeUnsafe("sidechat-hidden");

    expect(
      resolveThreadDetailSubscriptionLeaseIds({
        visibleThreadIds: [visibleSidechat],
        retainedThreadIds: [visibleSidechat, hiddenSidechat],
        serverThreadIds: new Set([visibleSidechat, hiddenSidechat]),
        retentionExcludedThreadIds: new Set([visibleSidechat, hiddenSidechat]),
      }),
    ).toEqual([visibleSidechat]);
  });

  it("notifies eviction subscribers so lease owners can refresh wiped detail", () => {
    vi.useFakeTimers();
    const threadId = ThreadId.makeUnsafe("thread-eviction-listener");
    const listener = vi.fn();
    const unsubscribe = subscribeThreadDetailEvictions(listener);

    const release = retainThreadDetailSubscription(threadId);
    release();
    vi.advanceTimersByTime(15 * 60 * 1000);

    expect(listener).toHaveBeenCalledWith(threadId);

    unsubscribe();
    const secondThreadId = ThreadId.makeUnsafe("thread-eviction-listener-2");
    const releaseSecond = retainThreadDetailSubscription(secondThreadId);
    releaseSecond();
    vi.advanceTimersByTime(15 * 60 * 1000);

    expect(listener).toHaveBeenCalledTimes(1);
  });

  it("releases normalized detail when an idle lease is evicted", () => {
    vi.useFakeTimers();
    const threadId = ThreadId.makeUnsafe("thread-detail-eviction");
    registerIdleSidebarThread(threadId);
    useStore.setState({
      messageIdsByThreadId: { [threadId]: [] },
      messageByThreadId: { [threadId]: {} },
      activityIdsByThreadId: { [threadId]: [] },
      activityByThreadId: { [threadId]: {} },
    });

    const release = retainThreadDetailSubscription(threadId);
    release();
    vi.advanceTimersByTime(15 * 60 * 1000);

    const state = useStore.getState();
    expect(state.messageIdsByThreadId?.[threadId]).toBeUndefined();
    expect(state.messageByThreadId?.[threadId]).toBeUndefined();
    expect(state.activityIdsByThreadId?.[threadId]).toBeUndefined();
    expect(state.activityByThreadId?.[threadId]).toBeUndefined();
  });

  const largeText = "x".repeat(4_000);
  it.each([
    [
      "message segments",
      (id: ThreadId) => ({
        messageIdsByThreadId: { [id]: ["m"] },
        messageByThreadId: {
          [id]: { m: { id: "m", text: "", textSegments: [{ id: "s", text: largeText }] } },
        },
      }),
    ],
    [
      "attachment previews",
      (id: ThreadId) => ({
        messageIdsByThreadId: { [id]: ["m"] },
        messageByThreadId: {
          [id]: { m: { id: "m", text: "", attachments: [{ id: "i", previewUrl: largeText }] } },
        },
      }),
    ],
    [
      "turn diffs",
      (id: ThreadId) => ({
        turnDiffIdsByThreadId: { [id]: ["t"] },
        turnDiffSummaryByThreadId: {
          [id]: { t: { turnId: "t", files: Array.from({ length: 50 }, () => ({ path: "a" })) } },
        },
      }),
    ],
  ])("counts %s toward the byte budget", (_name, slices) => {
    vi.useFakeTimers();
    const threadId = ThreadId.makeUnsafe("thread-heavy");
    registerIdleSidebarThread(threadId);
    useStore.setState(slices(threadId) as never);
    setRetainedThreadDetailByteBudgetForTests(4_000);
    retainThreadDetailSubscription(threadId)();
    vi.advanceTimersByTime(1_000);
    expect(isThreadDetailRetained(threadId)).toBe(false);
  });

  it("frees idle threads over the budget on an idle pass, never one on screen", () => {
    vi.useFakeTimers();
    const hidden = ThreadId.makeUnsafe("thread-idle-pass");
    const visible = ThreadId.makeUnsafe("thread-idle-pass-visible");
    for (const id of [hidden, visible]) {
      registerIdleSidebarThread(id);
      retainThreadDetailSubscription(id)();
    }
    useStore.setState({
      messageIdsByThreadId: { [hidden]: ["m"], [visible]: ["m"] },
      messageByThreadId: {
        [hidden]: { m: { id: "m", text: "hidden" } },
        [visible]: { m: { id: "m", text: "visible" } },
      },
    } as never);
    setVisibleThreadDetailIds([visible]);
    vi.advanceTimersByTime(1_000);
    expect(isThreadDetailRetained(hidden)).toBe(true);
    setRetainedThreadDetailByteBudgetForTests(0);
    runIdleCacheReclaimers({ force: true });
    expect(isThreadDetailRetained(hidden)).toBe(false);
    expect(isThreadDetailRetained(visible)).toBe(true);
  });

  it("reports retention ownership so lease owners can free detail nothing owns", () => {
    vi.useFakeTimers();
    const threadId = ThreadId.makeUnsafe("thread-ownership");

    const release = retainThreadDetailSubscription(threadId);
    expect(isThreadDetailRetained(threadId)).toBe(true);

    release();
    expect(isThreadDetailRetained(threadId)).toBe(true);

    vi.advanceTimersByTime(15 * 60 * 1000);
    expect(isThreadDetailRetained(threadId)).toBe(false);
  });

  it("stops owning an evicted thread whose detail a raced snapshot restored", () => {
    // Regression: eviction wipes detail and notifies lease owners, which refresh the
    // thread. When that snapshot lands before the lease drops, the restored slices
    // belong to no retention entry — and eviction only ever runs from a retention
    // entry, so the lease owner must be able to see that nothing owns them.
    vi.useFakeTimers();
    const threadId = ThreadId.makeUnsafe("thread-raced-snapshot");

    const release = retainThreadDetailSubscription(threadId);
    release();
    vi.advanceTimersByTime(15 * 60 * 1000);

    expect(getRetainedThreadDetailIdsSnapshot()).toEqual([]);

    // The refreshed snapshot lands and repopulates the store.
    useStore.setState({
      messageIdsByThreadId: { [threadId]: [] },
      messageByThreadId: { [threadId]: {} },
    });

    expect(isThreadDetailRetained(threadId)).toBe(false);
    expect(useStore.getState().messageByThreadId?.[threadId]).toBeDefined();

    // The lease owner evicts on lease drop precisely because retention disclaims it.
    useStore.getState().evictThreadDetail(threadId);
    expect(useStore.getState().messageByThreadId?.[threadId]).toBeUndefined();
  });
});
