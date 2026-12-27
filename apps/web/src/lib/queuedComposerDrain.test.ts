import { scopeLocalThread, scopeThread, sshHostId } from "@saint/shared/hostId";
import {
  ApprovalRequestId,
  MessageId,
  ThreadId,
  TurnId,
  type PendingClaudeCacheReview,
} from "@saint/contracts";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { QueuedComposerTurn } from "../composerDraftStore";
import { useComposerDraftStore } from "../composerDraftStore";
import { resetComposerDraftStore } from "../composerDraftStoreTestFixtures";
import { hostStores } from "../hosts/hostStores";
import { useStore } from "../store";
import { initialState } from "../storeState";
import { makeActivity, makeState, makeThread } from "../storeTestFixtures";
import type { Thread, ThreadSession } from "../types";
import { runComposerSendOnce } from "./composerSendOwnership";
import {
  armQueuedComposerSteerGate,
  claimQueuedComposerAutoDispatch,
  clearQueuedComposerAutoDispatchRetry,
  endQueuedComposerAutoDispatch,
  getQueuedComposerAutoDispatchRetryDelay,
  getQueuedComposerSteerGate,
  holdQueuedComposerTurnsForStop,
  isQueuedComposerAwaitingTurnStart,
  releaseQueuedComposerAutoDispatch,
  recordQueuedComposerAutoDispatchFailure,
  resetQueuedComposerDrainForTests,
  shouldAutoDispatchQueuedComposerTurn,
  startQueuedComposerDrainWatcher,
  tryBeginQueuedComposerAutoDispatch,
  type QueuedComposerAutoDispatchGates,
} from "./queuedComposerDrain";
import { deriveQueuedComposerPause } from "./queuedComposerPause";

const THREAD_ID = ThreadId.makeUnsafe("thread-1");
const LIVE_TURN_ID = TurnId.makeUnsafe("turn-live");

function makeCacheReview(
  status: PendingClaudeCacheReview["status"] = "pending",
): PendingClaudeCacheReview {
  return {
    reviewId: "cache-review-1",
    messageId: MessageId.makeUnsafe("held-message"),
    sourceEventSequence: 8,
    assessment: {
      observedAt: "2026-09-16T10:00:00.000Z",
      state: "likely-expired",
      source: "session-start",
    },
    status,
    createdAt: "2026-09-16T10:00:00.000Z",
  };
}

const OPEN_GATES: QueuedComposerAutoDispatchGates = {
  hasQueueableLiveTurn: false,
  phase: "ready",
  isSendBusy: false,
  isConnecting: false,
  isAwaitingTurnStart: false,
  steerGate: null,
  hasPendingApproval: false,
  hasPendingProgress: false,
  pendingUserInputCount: 0,
  queuedTurnCount: 1,
};

function makeQueuedChatTurn(id: string): QueuedComposerTurn {
  return {
    id,
    kind: "chat",
    createdAt: "2026-03-13T12:00:00.000Z",
    previewText: `queued ${id}`,
    prompt: `queued ${id}`,
    images: [],
    files: [],
    assistantSelections: [],
    browserAnnotations: [],
    terminalContexts: [],
    fileComments: [],
    pastedTexts: [],
    pullRequestContexts: [],
    skills: [],
    mentions: [],
    selectedProvider: "codex",
    selectedModel: "gpt-5",
    selectedPromptEffort: null,
    modelSelection: {
      provider: "codex",
      model: "gpt-5",
    },
    runtimeMode: "full-access",
    interactionMode: "default",
    envMode: "local",
  };
}

function makeSession(status: ThreadSession["status"], activeTurnId?: TurnId): ThreadSession {
  return {
    provider: "codex",
    status,
    orchestrationStatus: status === "running" ? "running" : "ready",
    createdAt: "2026-02-13T00:00:00.000Z",
    updatedAt: "2026-02-13T00:00:00.000Z",
    ...(activeTurnId ? { activeTurnId } : {}),
  };
}

function makeLatestTurn(
  state: NonNullable<Thread["latestTurn"]>["state"],
  turnId: TurnId = LIVE_TURN_ID,
): NonNullable<Thread["latestTurn"]> {
  return {
    turnId,
    state,
    requestedAt: "2026-03-13T11:59:00.000Z",
    startedAt: "2026-03-13T11:59:01.000Z",
    completedAt: state === "running" ? null : "2026-03-13T12:00:30.000Z",
    assistantMessageId: null,
  };
}

function seedThread(thread: Thread): void {
  useStore.setState(makeState(thread));
}

function startHeldSend(): { send: Promise<boolean>; settle: (accepted: boolean) => void } {
  let settle!: (accepted: boolean) => void;
  const send = runComposerSendOnce(
    THREAD_ID,
    () => new Promise<boolean>((resolve) => (settle = resolve)),
  );
  return { send, settle: (accepted) => settle(accepted) };
}

async function flushDrain(): Promise<void> {
  await Promise.resolve();
  await Promise.resolve();
}

describe("shouldAutoDispatchQueuedComposerTurn", () => {
  it("blocks drain while disconnected, connecting, or send-busy", () => {
    expect(shouldAutoDispatchQueuedComposerTurn({ ...OPEN_GATES, phase: "disconnected" })).toBe(
      false,
    );
    expect(
      shouldAutoDispatchQueuedComposerTurn({
        ...OPEN_GATES,
        phase: "connecting",
        isConnecting: true,
      }),
    ).toBe(false);
    expect(shouldAutoDispatchQueuedComposerTurn({ ...OPEN_GATES, isSendBusy: true })).toBe(false);
  });

  it("blocks drain while a steer gate, approval, or user input is outstanding", () => {
    expect(
      shouldAutoDispatchQueuedComposerTurn({
        ...OPEN_GATES,
        steerGate: {
          sawInterruptGap: false,
          gapStartedAt: null,
          armedActiveTurnId: "turn-original",
        },
      }),
    ).toBe(false);
    expect(shouldAutoDispatchQueuedComposerTurn({ ...OPEN_GATES, hasPendingApproval: true })).toBe(
      false,
    );
    expect(shouldAutoDispatchQueuedComposerTurn({ ...OPEN_GATES, hasPendingProgress: true })).toBe(
      false,
    );
    expect(shouldAutoDispatchQueuedComposerTurn({ ...OPEN_GATES, pendingUserInputCount: 1 })).toBe(
      false,
    );
  });

  it("blocks drain while the queue is paused after a stop or failure", () => {
    expect(shouldAutoDispatchQueuedComposerTurn({ ...OPEN_GATES, isQueuePaused: true })).toBe(
      false,
    );
    expect(shouldAutoDispatchQueuedComposerTurn({ ...OPEN_GATES, isQueuePaused: false })).toBe(
      true,
    );
  });
});

describe("deriveQueuedComposerPause", () => {
  const base = {
    activities: [],
    threadError: null,
    queuedTurnCount: 2,
    stoppedTurnId: null,
    resumedTurnId: null,
  } as const;

  it("keeps sending after a turn that ended normally or is still running", () => {
    expect(deriveQueuedComposerPause({ ...base, latestTurn: null })).toBeNull();
    expect(
      deriveQueuedComposerPause({ ...base, latestTurn: makeLatestTurn("completed") }),
    ).toBeNull();
    expect(
      deriveQueuedComposerPause({
        ...base,
        stoppedTurnId: LIVE_TURN_ID,
        latestTurn: makeLatestTurn("running"),
      }),
    ).toBeNull();
  });

  it("pauses after a user stop even when the provider settles the turn as completed", () => {
    for (const state of ["interrupted", "completed"] as const) {
      expect(
        deriveQueuedComposerPause({
          ...base,
          stoppedTurnId: LIVE_TURN_ID,
          latestTurn: makeLatestTurn(state),
        }),
      ).toEqual({ reason: "stopped", turnId: LIVE_TURN_ID });
    }
  });

  it("does not pause for an interrupt the user did not request, such as a steer", () => {
    expect(
      deriveQueuedComposerPause({ ...base, latestTurn: makeLatestTurn("interrupted") }),
    ).toBeNull();
  });

  it("pauses after a failed turn", () => {
    expect(deriveQueuedComposerPause({ ...base, latestTurn: makeLatestTurn("error") })).toEqual({
      reason: "error",
      turnId: LIVE_TURN_ID,
    });
  });

  it("names a usage limit that ended the turn", () => {
    const rateLimited = makeActivity({
      kind: "account.rate-limited",
      payload: { status: "rejected" },
      turnId: LIVE_TURN_ID,
      createdAt: "2026-03-13T12:00:20.000Z",
    });
    expect(
      deriveQueuedComposerPause({
        ...base,
        activities: [rateLimited],
        latestTurn: makeLatestTurn("completed"),
      }),
    ).toEqual({ reason: "usage-limit", turnId: LIVE_TURN_ID });
    expect(
      deriveQueuedComposerPause({
        ...base,
        threadError: "Claude usage limit reached. Try again later.",
        latestTurn: makeLatestTurn("error"),
      }),
    ).toEqual({ reason: "usage-limit", turnId: LIVE_TURN_ID });
  });

  it("does not pause a newer completed turn for a late rejection owned by an older turn", () => {
    expect(
      deriveQueuedComposerPause({
        ...base,
        latestTurn: makeLatestTurn("completed"),
        activities: [
          makeActivity({
            kind: "account.rate-limited",
            payload: { status: "rejected" },
            turnId: TurnId.makeUnsafe("turn-older"),
            createdAt: "2026-03-13T12:00:20.000Z",
          }),
        ],
      }),
    ).toBeNull();
  });

  it("keeps a stop pause through a turn the server promoted from its own queue", () => {
    expect(
      deriveQueuedComposerPause({
        ...base,
        stoppedTurnId: LIVE_TURN_ID,
        latestTurn: makeLatestTurn("completed", TurnId.makeUnsafe("turn-server-promoted")),
      }),
    ).toEqual({ reason: "stopped", turnId: "turn-server-promoted" });
  });

  it("releases a failure pause on Resume, on an empty queue, or after a newer normal turn", () => {
    expect(
      deriveQueuedComposerPause({
        ...base,
        queuedTurnCount: 0,
        latestTurn: makeLatestTurn("error"),
      }),
    ).toBeNull();
    expect(
      deriveQueuedComposerPause({
        ...base,
        resumedTurnId: LIVE_TURN_ID,
        latestTurn: makeLatestTurn("error"),
      }),
    ).toBeNull();
    expect(
      deriveQueuedComposerPause({
        ...base,
        resumedTurnId: LIVE_TURN_ID,
        latestTurn: makeLatestTurn("completed", TurnId.makeUnsafe("turn-sent-by-hand")),
      }),
    ).toBeNull();
  });
});

describe("queued composer drain watcher", () => {
  type DrainDispatch = NonNullable<
    NonNullable<Parameters<typeof startQueuedComposerDrainWatcher>[0]>["dispatch"]
  >;
  const dispatch = vi.fn<DrainDispatch>(async () => true);

  beforeEach(() => {
    resetQueuedComposerDrainForTests();
    resetComposerDraftStore();
    useStore.setState(initialState);
    dispatch.mockReset();
    dispatch.mockResolvedValue(true);
    startQueuedComposerDrainWatcher({ dispatch });
  });

  afterEach(() => {
    vi.useRealTimers();
    resetQueuedComposerDrainForTests();
    resetComposerDraftStore();
    useStore.setState(initialState);
  });

  it("sends a remote host's queued turn through that host once it is live", async () => {
    const hostId = sshHostId("0a1b2c3d");
    const remoteThreadId = ThreadId.makeUnsafe("remote-thread");
    hostStores
      .get(hostId)
      .setState(makeState(makeThread({ id: remoteThreadId, session: makeSession("ready") })));
    useComposerDraftStore
      .getState()
      .enqueueQueuedTurn(scopeThread(hostId, remoteThreadId), makeQueuedChatTurn("queued-remote"));

    await flushDrain();
    expect(dispatch).not.toHaveBeenCalled();

    hostStores.setStatus(hostId, "live");
    await flushDrain();
    expect(dispatch).toHaveBeenCalledTimes(1);
    expect(dispatch.mock.calls[0]?.[0]).toMatchObject({ hostId, threadId: remoteThreadId });
    expect(
      useComposerDraftStore.getState().draftsByThreadId[scopeThread(hostId, remoteThreadId)]
        ?.queuedTurns ?? [],
    ).toHaveLength(0);
    hostStores.remove(hostId);
  });

  it("holds every cache review status without consuming retries and resumes after clearance", async () => {
    vi.useFakeTimers();
    const idleThread = makeThread({ id: THREAD_ID, session: makeSession("ready") });
    seedThread({ ...idleThread, claudeCacheReview: makeCacheReview() });
    useComposerDraftStore
      .getState()
      .enqueueQueuedTurn(scopeLocalThread(THREAD_ID), makeQueuedChatTurn("queued-held"));

    for (const status of ["pending", "responding", "compacting", "failed", "uncertain"] as const) {
      seedThread({ ...idleThread, claudeCacheReview: makeCacheReview(status) });
      await flushDrain();
      await vi.advanceTimersByTimeAsync(60_000);
      expect(dispatch).not.toHaveBeenCalled();
      expect(getQueuedComposerAutoDispatchRetryDelay(THREAD_ID, "queued-held")).toBeUndefined();
      expect(
        useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(THREAD_ID)]?.queuedTurns,
      ).toHaveLength(1);
    }

    seedThread({ ...idleThread, claudeCacheReview: null });
    await flushDrain();
    expect(dispatch).toHaveBeenCalledTimes(1);
    expect(dispatch.mock.calls[0]?.[0].queuedTurn.id).toBe("queued-held");
    expect(
      useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(THREAD_ID)]?.queuedTurns ??
        [],
    ).toHaveLength(0);
  });

  it("does not charge a failed drain attempt to retries when a cache review appeared during dispatch", async () => {
    const idleThread = makeThread({ id: THREAD_ID, session: makeSession("ready") });
    seedThread(idleThread);
    dispatch.mockImplementationOnce(async () => {
      seedThread({ ...idleThread, claudeCacheReview: makeCacheReview() });
      return false;
    });
    useComposerDraftStore
      .getState()
      .enqueueQueuedTurn(scopeLocalThread(THREAD_ID), makeQueuedChatTurn("queued-race"));

    await flushDrain();
    await flushDrain();
    expect(dispatch).toHaveBeenCalledTimes(1);
    expect(getQueuedComposerAutoDispatchRetryDelay(THREAD_ID, "queued-race")).toBeUndefined();
    expect(
      useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(THREAD_ID)]?.queuedTurns,
    ).toHaveLength(1);

    seedThread({ ...idleThread, claudeCacheReview: null });
    await flushDrain();
    expect(dispatch).toHaveBeenCalledTimes(2);
  });

  it("acknowledges the held message by id without draining or resending it", async () => {
    const idleThread = makeThread({ id: THREAD_ID, session: makeSession("ready") });
    seedThread(idleThread);
    useComposerDraftStore
      .getState()
      .enqueueQueuedTurn(scopeLocalThread(THREAD_ID), makeQueuedChatTurn("queued-first"));
    useComposerDraftStore
      .getState()
      .enqueueQueuedTurn(scopeLocalThread(THREAD_ID), makeQueuedChatTurn("queued-second"));
    await flushDrain();
    expect(dispatch).toHaveBeenCalledTimes(1);
    expect(isQueuedComposerAwaitingTurnStart(THREAD_ID)).toBe(true);

    seedThread({
      ...idleThread,
      claudeCacheReview: { ...makeCacheReview(), reviewId: "unrelated-review" },
    });
    await flushDrain();
    expect(isQueuedComposerAwaitingTurnStart(THREAD_ID)).toBe(true);

    const messageId = dispatch.mock.calls[0]?.[0].messageId;
    expect(messageId).toBeDefined();
    seedThread({
      ...idleThread,
      claudeCacheReview: { ...makeCacheReview(), messageId: messageId! },
    });
    await flushDrain();
    expect(isQueuedComposerAwaitingTurnStart(THREAD_ID)).toBe(false);
    expect(dispatch).toHaveBeenCalledTimes(1);
    expect(
      useComposerDraftStore
        .getState()
        .draftsByThreadId[scopeLocalThread(THREAD_ID)]?.queuedTurns.map(({ id }) => id),
    ).toEqual(["queued-second"]);

    seedThread({ ...idleThread, claudeCacheReview: null });
    await flushDrain();
    expect(dispatch).toHaveBeenCalledTimes(2);
    expect(dispatch.mock.calls[1]?.[0].queuedTurn.id).toBe("queued-second");
  });

  it("consumes a queued message whose durable review arrived despite a lost dispatch acknowledgement", async () => {
    const idleThread = makeThread({ id: THREAD_ID, session: makeSession("ready") });
    seedThread(idleThread);
    dispatch.mockImplementationOnce(async ({ messageId }) => {
      seedThread({
        ...idleThread,
        claudeCacheReview: { ...makeCacheReview(), messageId: messageId! },
      });
      return false;
    });
    useComposerDraftStore
      .getState()
      .enqueueQueuedTurn(scopeLocalThread(THREAD_ID), makeQueuedChatTurn("accepted-held"));
    await flushDrain();
    await flushDrain();
    expect(dispatch).toHaveBeenCalledTimes(1);
    expect(
      useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(THREAD_ID)]?.queuedTurns ??
        [],
    ).toHaveLength(0);
    seedThread({ ...idleThread, claudeCacheReview: null });
    await flushDrain();
    expect(dispatch).toHaveBeenCalledTimes(1);
  });

  it("resets an exhausted retry budget when a claimed chat resolves its cache review", async () => {
    const idleThread = makeThread({ id: THREAD_ID, session: makeSession("ready") });
    claimQueuedComposerAutoDispatch(THREAD_ID);
    seedThread({ ...idleThread, claudeCacheReview: makeCacheReview() });
    useComposerDraftStore
      .getState()
      .enqueueQueuedTurn(scopeLocalThread(THREAD_ID), makeQueuedChatTurn("queued-claimed"));
    for (let attempt = 0; attempt < 4; attempt += 1) {
      recordQueuedComposerAutoDispatchFailure(THREAD_ID, "queued-claimed");
    }
    expect(getQueuedComposerAutoDispatchRetryDelay(THREAD_ID, "queued-claimed")).toBeNull();

    seedThread({ ...idleThread, claudeCacheReview: null });
    expect(getQueuedComposerAutoDispatchRetryDelay(THREAD_ID, "queued-claimed")).toBeUndefined();
    await flushDrain();
    expect(dispatch).not.toHaveBeenCalled();
    releaseQueuedComposerAutoDispatch(THREAD_ID);
    await flushDrain();
    expect(dispatch).toHaveBeenCalledTimes(1);
  });

  it("drains a backgrounded thread when its live turn settles and ChatView is unmounted", async () => {
    seedThread(
      makeThread({
        id: THREAD_ID,
        session: makeSession("running", LIVE_TURN_ID),
      }),
    );
    useComposerDraftStore
      .getState()
      .enqueueQueuedTurn(scopeLocalThread(THREAD_ID), makeQueuedChatTurn("queued-1"));

    await flushDrain();
    expect(dispatch).not.toHaveBeenCalled();

    seedThread(
      makeThread({
        id: THREAD_ID,
        session: makeSession("ready"),
      }),
    );

    await vi.waitFor(() => {
      expect(dispatch).toHaveBeenCalledTimes(1);
    });
    expect(dispatch).toHaveBeenCalledWith(
      expect.objectContaining({
        threadId: THREAD_ID,
        dispatchMode: "queue",
        queuedTurn: expect.objectContaining({ id: "queued-1" }),
      }),
    );
    expect(
      useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(THREAD_ID)]?.queuedTurns ??
        [],
    ).toEqual([]);
  });

  it("holds a background queue after a stopped turn until the user resumes it", async () => {
    seedThread(
      makeThread({
        id: THREAD_ID,
        session: makeSession("running", LIVE_TURN_ID),
        latestTurn: makeLatestTurn("running"),
      }),
    );
    useComposerDraftStore
      .getState()
      .enqueueQueuedTurn(scopeLocalThread(THREAD_ID), makeQueuedChatTurn("queued-1"));
    useComposerDraftStore
      .getState()
      .enqueueQueuedTurn(scopeLocalThread(THREAD_ID), makeQueuedChatTurn("queued-2"));
    holdQueuedComposerTurnsForStop(THREAD_ID);

    // Claude can settle a stopped turn as "completed"; the recorded stop still holds.
    seedThread(
      makeThread({
        id: THREAD_ID,
        session: makeSession("ready"),
        latestTurn: makeLatestTurn("completed"),
      }),
    );
    await flushDrain();
    await flushDrain();
    expect(dispatch).not.toHaveBeenCalled();
    expect(
      useComposerDraftStore
        .getState()
        .draftsByThreadId[scopeLocalThread(THREAD_ID)]?.queuedTurns.map((t) => t.id),
    ).toEqual(["queued-1", "queued-2"]);

    useComposerDraftStore.getState().resumeQueuedTurns(scopeLocalThread(THREAD_ID), LIVE_TURN_ID);
    await vi.waitFor(() => {
      expect(dispatch).toHaveBeenCalledTimes(1);
    });
    expect(dispatch).toHaveBeenCalledWith(
      expect.objectContaining({ queuedTurn: expect.objectContaining({ id: "queued-1" }) }),
    );
  });

  it("withdraws the stop hold when the stop request fails", async () => {
    seedThread(
      makeThread({
        id: THREAD_ID,
        session: makeSession("running", LIVE_TURN_ID),
        latestTurn: makeLatestTurn("running"),
      }),
    );
    useComposerDraftStore
      .getState()
      .enqueueQueuedTurn(scopeLocalThread(THREAD_ID), makeQueuedChatTurn("queued-1"));
    const releaseHold = holdQueuedComposerTurnsForStop(THREAD_ID);
    expect(
      useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(THREAD_ID)]
        ?.queueStoppedTurnId,
    ).toBe(LIVE_TURN_ID);

    releaseHold();
    seedThread(
      makeThread({
        id: THREAD_ID,
        session: makeSession("ready"),
        latestTurn: makeLatestTurn("completed"),
      }),
    );
    await vi.waitFor(() => {
      expect(dispatch).toHaveBeenCalledTimes(1);
    });
  });

  it("keeps draining a background queue after a turn that completed normally", async () => {
    seedThread(
      makeThread({
        id: THREAD_ID,
        session: makeSession("running", LIVE_TURN_ID),
        latestTurn: makeLatestTurn("running"),
      }),
    );
    useComposerDraftStore
      .getState()
      .enqueueQueuedTurn(scopeLocalThread(THREAD_ID), makeQueuedChatTurn("queued-1"));
    seedThread(
      makeThread({
        id: THREAD_ID,
        session: makeSession("ready"),
        latestTurn: makeLatestTurn("completed"),
      }),
    );
    await vi.waitFor(() => {
      expect(dispatch).toHaveBeenCalledTimes(1);
    });
  });

  it("waits for the dispatched background turn to start before sending the next item", async () => {
    seedThread(
      makeThread({
        id: THREAD_ID,
        session: makeSession("ready"),
      }),
    );
    useComposerDraftStore
      .getState()
      .enqueueQueuedTurn(scopeLocalThread(THREAD_ID), makeQueuedChatTurn("queued-1"));
    useComposerDraftStore
      .getState()
      .enqueueQueuedTurn(scopeLocalThread(THREAD_ID), makeQueuedChatTurn("queued-2"));

    await vi.waitFor(() => {
      expect(dispatch).toHaveBeenCalledTimes(1);
    });
    await flushDrain();
    expect(dispatch).toHaveBeenCalledTimes(1);
    expect(isQueuedComposerAwaitingTurnStart(THREAD_ID)).toBe(true);
    expect(
      useComposerDraftStore
        .getState()
        .draftsByThreadId[scopeLocalThread(THREAD_ID)]?.queuedTurns.map(({ id }) => id),
    ).toEqual(["queued-2"]);

    // The session starts before it names its turn.
    for (const session of [
      makeSession("connecting"),
      makeSession("running"),
      makeSession("ready"),
      makeSession("running", LIVE_TURN_ID),
    ]) {
      seedThread(makeThread({ id: THREAD_ID, session }));
      await flushDrain();
      expect(dispatch).toHaveBeenCalledTimes(1);
    }

    seedThread(
      makeThread({
        id: THREAD_ID,
        session: makeSession("ready"),
      }),
    );
    await vi.waitFor(() => {
      expect(dispatch).toHaveBeenCalledTimes(2);
    });
    expect(dispatch.mock.calls[1]?.[0]).toEqual(
      expect.objectContaining({
        queuedTurn: expect.objectContaining({ id: "queued-2" }),
      }),
    );
  });

  it("bounds retries when background dispatch keeps failing", async () => {
    vi.useFakeTimers();
    dispatch.mockResolvedValue(false);
    seedThread(
      makeThread({
        id: THREAD_ID,
        session: makeSession("ready"),
      }),
    );
    useComposerDraftStore
      .getState()
      .enqueueQueuedTurn(scopeLocalThread(THREAD_ID), makeQueuedChatTurn("queued-failing"));

    await flushDrain();
    expect(dispatch).toHaveBeenCalledTimes(1);
    await flushDrain();
    expect(dispatch).toHaveBeenCalledTimes(1);

    await vi.advanceTimersByTimeAsync(1_000);
    expect(dispatch).toHaveBeenCalledTimes(2);
    await vi.advanceTimersByTimeAsync(5_000);
    expect(dispatch).toHaveBeenCalledTimes(3);
    await vi.advanceTimersByTimeAsync(15_000);
    expect(dispatch).toHaveBeenCalledTimes(4);

    await vi.advanceTimersByTimeAsync(60_000);
    await flushDrain();
    expect(dispatch).toHaveBeenCalledTimes(4);
  });

  it("shares the bounded retry budget with a claimed ChatView drain", () => {
    resetQueuedComposerDrainForTests();
    let now = 10_000;
    startQueuedComposerDrainWatcher({ dispatch, now: () => now });
    claimQueuedComposerAutoDispatch(THREAD_ID);
    useComposerDraftStore
      .getState()
      .enqueueQueuedTurn(scopeLocalThread(THREAD_ID), makeQueuedChatTurn("queued-claimed-failing"));

    recordQueuedComposerAutoDispatchFailure(THREAD_ID, "queued-claimed-failing");
    expect(getQueuedComposerAutoDispatchRetryDelay(THREAD_ID, "queued-claimed-failing")).toBe(
      1_000,
    );
    seedThread(
      makeThread({
        id: THREAD_ID,
        session: makeSession("ready"),
        error: "Turn start failed for test.",
      }),
    );
    expect(getQueuedComposerAutoDispatchRetryDelay(THREAD_ID, "queued-claimed-failing")).toBe(
      1_000,
    );

    now += 1_000;
    recordQueuedComposerAutoDispatchFailure(THREAD_ID, "queued-claimed-failing");
    expect(getQueuedComposerAutoDispatchRetryDelay(THREAD_ID, "queued-claimed-failing")).toBe(
      5_000,
    );

    now += 5_000;
    recordQueuedComposerAutoDispatchFailure(THREAD_ID, "queued-claimed-failing");
    expect(getQueuedComposerAutoDispatchRetryDelay(THREAD_ID, "queued-claimed-failing")).toBe(
      15_000,
    );

    now += 15_000;
    recordQueuedComposerAutoDispatchFailure(THREAD_ID, "queued-claimed-failing");
    expect(getQueuedComposerAutoDispatchRetryDelay(THREAD_ID, "queued-claimed-failing")).toBeNull();

    clearQueuedComposerAutoDispatchRetry(THREAD_ID);
    expect(
      getQueuedComposerAutoDispatchRetryDelay(THREAD_ID, "queued-claimed-failing"),
    ).toBeUndefined();
  });

  it("does not schedule drain work for unrelated streaming message updates", async () => {
    resetQueuedComposerDrainForTests();
    const now = vi.fn(() => Date.now());
    startQueuedComposerDrainWatcher({ dispatch, now });
    const streamingMessage = {
      id: MessageId.makeUnsafe("assistant-streaming"),
      role: "assistant" as const,
      text: "first chunk",
      createdAt: "2026-02-13T00:00:01.000Z",
      streaming: true,
    };
    seedThread(
      makeThread({
        id: THREAD_ID,
        session: makeSession("running", LIVE_TURN_ID),
        messages: [streamingMessage],
      }),
    );
    useComposerDraftStore
      .getState()
      .enqueueQueuedTurn(scopeLocalThread(THREAD_ID), makeQueuedChatTurn("queued-streaming"));
    await flushDrain();
    expect(dispatch).not.toHaveBeenCalled();
    now.mockClear();

    seedThread(
      makeThread({
        id: THREAD_ID,
        session: makeSession("running", LIVE_TURN_ID),
        messages: [{ ...streamingMessage, text: "first chunk, second chunk" }],
      }),
    );
    await flushDrain();

    expect(now).not.toHaveBeenCalled();
    expect(dispatch).not.toHaveBeenCalled();
  });

  it("does not drain a claimed thread, then drains after ChatView unmounts", async () => {
    seedThread(
      makeThread({
        id: THREAD_ID,
        session: makeSession("ready"),
      }),
    );
    claimQueuedComposerAutoDispatch(THREAD_ID);
    useComposerDraftStore
      .getState()
      .enqueueQueuedTurn(scopeLocalThread(THREAD_ID), makeQueuedChatTurn("queued-open"));

    await flushDrain();
    expect(dispatch).not.toHaveBeenCalled();
    expect(
      useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(THREAD_ID)]?.queuedTurns,
    ).toHaveLength(1);

    releaseQueuedComposerAutoDispatch(THREAD_ID);

    await vi.waitFor(() => {
      expect(dispatch).toHaveBeenCalledTimes(1);
    });
    expect(
      useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(THREAD_ID)]?.queuedTurns ??
        [],
    ).toEqual([]);
  });

  it.each(["before", "after"] as const)(
    "keeps a queued message behind a steer whose turn starts %s the send settles",
    async (order) => {
      const queuedIds = () =>
        useComposerDraftStore
          .getState()
          .draftsByThreadId[scopeLocalThread(THREAD_ID)]?.queuedTurns.map(({ id }) => id) ?? [];
      const showTurn = (state: "running" | "completed", turnId: TurnId) => {
        seedThread(
          makeThread({
            id: THREAD_ID,
            session: state === "running" ? makeSession("running", turnId) : makeSession("ready"),
            latestTurn: makeLatestTurn(state, turnId),
          }),
        );
        return flushDrain();
      };
      const steerTurnId = TurnId.makeUnsafe("turn-steer");

      await showTurn("running", LIVE_TURN_ID);
      claimQueuedComposerAutoDispatch(THREAD_ID);
      useComposerDraftStore
        .getState()
        .enqueueQueuedTurn(scopeLocalThread(THREAD_ID), makeQueuedChatTurn("queued-behind-steer"));
      const steer = startHeldSend();
      releaseQueuedComposerAutoDispatch(THREAD_ID);
      await showTurn("completed", LIVE_TURN_ID);
      expect(dispatch).not.toHaveBeenCalled();

      if (order === "before") await showTurn("running", steerTurnId);
      steer.settle(true);
      await steer.send;
      await flushDrain();
      expect(dispatch).not.toHaveBeenCalled();
      expect(queuedIds()).toEqual(["queued-behind-steer"]);

      if (order === "after") await showTurn("running", steerTurnId);
      await showTurn("completed", steerTurnId);
      await vi.waitFor(() => {
        expect(dispatch).toHaveBeenCalledTimes(1);
      });
      expect(queuedIds()).toEqual([]);
    },
  );

  it("drains once a send that was still running fails", async () => {
    seedThread(makeThread({ id: THREAD_ID, session: makeSession("ready") }));
    const held = startHeldSend();
    useComposerDraftStore
      .getState()
      .enqueueQueuedTurn(scopeLocalThread(THREAD_ID), makeQueuedChatTurn("after-send"));
    await flushDrain();
    expect(dispatch).not.toHaveBeenCalled();

    held.settle(false);
    await held.send;
    await vi.waitFor(() => {
      expect(dispatch).toHaveBeenCalledTimes(1);
    });
  });

  it("does not drain while an approval is pending", async () => {
    seedThread(
      makeThread({
        id: THREAD_ID,
        session: makeSession("ready"),
        hasPendingApprovals: true,
        activities: [
          makeActivity({
            id: "approval-requested",
            kind: "approval.requested",
            summary: "Command approval requested",
            tone: "approval",
            payload: {
              requestId: "req-drain-approval",
              lifecycleGeneration: "generation-drain",
              requestKind: "command",
            },
          }),
        ],
        pendingInteractions: [
          {
            interactionKind: "approval",
            requestId: ApprovalRequestId.makeUnsafe("req-drain-approval"),
            threadId: THREAD_ID,
            turnId: null,
            lifecycleGeneration: "generation-drain",
            status: "pending",
            decision: null,
            responseCommandId: null,
            responseRequestedAt: null,
            createdAt: "2026-02-13T00:00:01.000Z",
            resolvedAt: null,
          },
        ],
      }),
    );
    useComposerDraftStore
      .getState()
      .enqueueQueuedTurn(scopeLocalThread(THREAD_ID), makeQueuedChatTurn("queued-approval"));

    await flushDrain();
    expect(dispatch).not.toHaveBeenCalled();
  });

  it("does not let ChatView send the same queue head the watcher already started", async () => {
    let resolveDispatch: ((value: boolean) => void) | undefined;
    dispatch.mockImplementationOnce(
      () =>
        new Promise<boolean>((resolve) => {
          resolveDispatch = resolve;
        }),
    );
    seedThread(
      makeThread({
        id: THREAD_ID,
        session: makeSession("ready"),
      }),
    );
    useComposerDraftStore
      .getState()
      .enqueueQueuedTurn(scopeLocalThread(THREAD_ID), makeQueuedChatTurn("queued-overlap-focus"));

    await vi.waitFor(() => {
      expect(dispatch).toHaveBeenCalledTimes(1);
    });

    claimQueuedComposerAutoDispatch(THREAD_ID);
    expect(tryBeginQueuedComposerAutoDispatch(THREAD_ID)).toBe(false);

    resolveDispatch?.(true);
    await vi.waitFor(() => {
      expect(
        useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(THREAD_ID)]
          ?.queuedTurns ?? [],
      ).toEqual([]);
    });
    expect(dispatch).toHaveBeenCalledTimes(1);
  });

  it("does not let the watcher send a queue head ChatView already started after unmount", async () => {
    seedThread(
      makeThread({
        id: THREAD_ID,
        session: makeSession("ready"),
      }),
    );
    claimQueuedComposerAutoDispatch(THREAD_ID);
    useComposerDraftStore
      .getState()
      .enqueueQueuedTurn(scopeLocalThread(THREAD_ID), makeQueuedChatTurn("queued-overlap-unmount"));
    expect(tryBeginQueuedComposerAutoDispatch(THREAD_ID)).toBe(true);

    releaseQueuedComposerAutoDispatch(THREAD_ID);
    await flushDrain();
    expect(dispatch).not.toHaveBeenCalled();

    endQueuedComposerAutoDispatch(THREAD_ID);
    await vi.waitFor(() => {
      expect(dispatch).toHaveBeenCalledTimes(1);
    });
  });

  it("restores the shared steer gate after ChatView unmounts and remounts during the interrupt gap", async () => {
    seedThread(
      makeThread({
        id: THREAD_ID,
        session: makeSession("ready"),
      }),
    );
    const armedGate = {
      sawInterruptGap: false,
      gapStartedAt: null,
      armedActiveTurnId: "turn-original",
    };
    armQueuedComposerSteerGate(THREAD_ID, armedGate);
    useComposerDraftStore
      .getState()
      .enqueueQueuedTurn(scopeLocalThread(THREAD_ID), makeQueuedChatTurn("queued-steer-remount"));

    claimQueuedComposerAutoDispatch(THREAD_ID);
    releaseQueuedComposerAutoDispatch(THREAD_ID);
    await flushDrain();
    expect(dispatch).not.toHaveBeenCalled();

    const restoredGate = getQueuedComposerSteerGate(THREAD_ID);
    expect(restoredGate).not.toBeNull();
    claimQueuedComposerAutoDispatch(THREAD_ID);
    expect(getQueuedComposerSteerGate(THREAD_ID)).toEqual(restoredGate);
    expect(
      shouldAutoDispatchQueuedComposerTurn({
        ...OPEN_GATES,
        steerGate: restoredGate,
      }),
    ).toBe(false);
  });
});
