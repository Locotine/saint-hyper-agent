import { ThreadId, TurnId, type OrchestrationThreadShell } from "@saint/contracts";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { makeReadModelThread, makeState, makeThread } from "../storeTestFixtures";
import {
  canBatchBackgroundShell,
  createBackgroundShellBatch,
  flushBackgroundShellUpdates,
} from "./-backgroundShellBatch";

const thread = makeReadModelThread({}) as unknown as OrchestrationThreadShell;
const update = (sequence: number) => ({ kind: "thread-upserted" as const, sequence, thread });

describe("background shell updates", () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => vi.useRealTimers());

  it("publishes events from separate tasks in order without restarting the deadline", () => {
    const publish = vi.fn();
    const batch = createBackgroundShellBatch(publish, 100);
    batch.push(update(1));
    setTimeout(() => batch.push(update(2)), 5);
    vi.advanceTimersByTime(15);
    expect(publish).not.toHaveBeenCalled();
    vi.advanceTimersByTime(1);
    expect(publish).toHaveBeenCalledExactlyOnceWith([update(1), update(2)]);
    expect(vi.getTimerCount()).toBe(0);
  });

  it("publishes a full batch at once and leaves no timer behind after a flush", () => {
    const publish = vi.fn();
    const batch = createBackgroundShellBatch(publish, 2);
    batch.push(update(1));
    batch.push(update(2));
    expect(publish).toHaveBeenCalledExactlyOnceWith([update(1), update(2)]);
    batch.push(update(3));
    batch.flush();
    batch.flush();
    vi.runAllTimers();
    expect(publish).toHaveBeenCalledTimes(2);
    expect(publish).toHaveBeenLastCalledWith([update(3)]);
  });

  it("flushes the waiting updates of every host together", () => {
    const local = vi.fn();
    const remote = vi.fn();
    const idle = vi.fn();
    createBackgroundShellBatch(idle, 10);
    createBackgroundShellBatch(local, 10).push(update(1));
    createBackgroundShellBatch(remote, 10).push(update(7));
    flushBackgroundShellUpdates();
    expect(local).toHaveBeenCalledExactlyOnceWith([update(1)]);
    expect(remote).toHaveBeenCalledExactlyOnceWith([update(7)]);
    expect(idle).not.toHaveBeenCalled();
    expect(vi.getTimerCount()).toBe(0);
  });

  it("lets only plain metadata of a known thread wait", () => {
    const state = makeState(makeThread());
    expect(canBatchBackgroundShell(state, { ...thread, title: "Renamed" })).toBe(true);

    const turn = {
      turnId: TurnId.makeUnsafe("next"),
      state: "running",
      requestedAt: thread.createdAt,
      startedAt: thread.createdAt,
      completedAt: null,
      assistantMessageId: null,
    } as const;
    const immediate: Partial<OrchestrationThreadShell>[] = [
      { id: ThreadId.makeUnsafe("fresh") },
      { archivedAt: thread.createdAt },
      { hasPendingApprovals: true },
      { hasPendingUserInput: true },
      { hasActionableProposedPlan: true },
      { snoozeReminderAt: thread.createdAt },
      { snoozedUntil: thread.createdAt },
      { latestTurn: turn },
      {
        session: {
          threadId: thread.id,
          status: "ready",
          providerName: "codex",
          runtimeMode: "full-access",
          activeTurnId: null,
          lastError: null,
          updatedAt: thread.createdAt,
        },
      },
    ];
    for (const change of immediate) {
      expect(canBatchBackgroundShell(state, { ...thread, ...change }), JSON.stringify(change)).toBe(
        false,
      );
    }
    // Clearing a request is as urgent as raising one.
    expect(
      canBatchBackgroundShell(makeState(makeThread({ hasPendingUserInput: true })), thread),
    ).toBe(false);
    // The same turn settling is a transition too.
    const running = makeState(makeThread({ latestTurn: turn }));
    expect(canBatchBackgroundShell(running, { ...thread, latestTurn: turn })).toBe(true);
    expect(
      canBatchBackgroundShell(running, {
        ...thread,
        latestTurn: { ...turn, state: "completed", completedAt: thread.createdAt },
      }),
    ).toBe(false);
  });
});
