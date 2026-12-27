import {
  ORCHESTRATION_WS_METHODS,
  ProjectId,
  ThreadId,
  type OrchestrationShellStreamItem,
} from "@saint/contracts";
import { scopeThread, sshHostId, type HostId } from "@saint/shared/hostId";
import { afterEach, describe, expect, it, vi } from "vitest";

import { makeReadModelThread, makeShellSnapshot } from "../storeTestFixtures";

const draftCalls = vi.hoisted(() => ({
  marked: [] as unknown[][],
  finalized: [] as unknown[][],
  drafts: {} as Record<string, unknown>,
}));
vi.mock("../composerDraftStore", () => ({
  markPromotedDraftThreads: (hostId: unknown, ids: Set<string>) =>
    draftCalls.marked.push([hostId, [...ids]]),
  finalizePromotedDraftThreads: (hostId: unknown, ids: Set<string>) =>
    draftCalls.finalized.push([hostId, [...ids]]),
  useComposerDraftStore: {
    getState: () => ({ draftThreadsByThreadId: draftCalls.drafts }),
  },
}));
import { createHostShellPump, type HostShellStatus } from "./hostShellPump";
import { releaseRemoteHostThreadDetail, retainRemoteHostThreadDetail } from "./hostThreadDetail";

const hostA = sshHostId("a1b2c3d4");

function snapshotItem(sequence: number, threadIds: string[] = ["thread-1"]) {
  const base = makeShellSnapshot(makeReadModelThread({ id: ThreadId.makeUnsafe("thread-1") }));
  return {
    kind: "snapshot",
    snapshot: {
      ...base,
      snapshotSequence: sequence,
      threads: threadIds.map((id) => ({
        ...base.threads[0]!,
        id: ThreadId.makeUnsafe(id),
        projectId: ProjectId.makeUnsafe("project-1"),
      })),
    },
  } as OrchestrationShellStreamItem;
}

function threadUpserted(sequence: number, id: string) {
  const base = snapshotItem(1).kind === "snapshot" ? snapshotItem(1) : null;
  const thread = (base as Extract<OrchestrationShellStreamItem, { kind: "snapshot" }>).snapshot
    .threads[0]!;
  return {
    kind: "thread-upserted",
    sequence,
    thread: { ...thread, id: ThreadId.makeUnsafe(id) },
  } as OrchestrationShellStreamItem;
}

async function setup(hostId: HostId = hostA) {
  vi.resetModules();
  const { createHostStore } = await import("../store");
  const store = createHostStore(hostId);
  let push: (item: OrchestrationShellStreamItem) => void = () => undefined;
  let state: (value: string) => void = () => undefined;
  const unsubscribe = vi.fn();
  const request = vi.fn(async () => undefined);
  const statuses: HostShellStatus[] = [];
  const pump = createHostShellPump({
    hostId,
    store,
    transport: {
      subscribe: (_channel, listener) => {
        push = (data) => listener({ data });
        return unsubscribe;
      },
      request: request as never,
      onStateChange: (listener) => {
        state = listener;
        return () => undefined;
      },
    },
    onStatus: (status) => statuses.push(status),
  });
  const threadIds = () => store.getState().threadIds ?? [];
  return {
    store,
    pump,
    push: (i: OrchestrationShellStreamItem) => push(i),
    state: (v: string) => state(v),
    request,
    unsubscribe,
    statuses,
    threadIds,
  };
}

describe("createHostShellPump", () => {
  afterEach(() => vi.useRealTimers());

  it("starts the host's shell stream and reports connecting", async () => {
    const host = await setup();
    expect(host.request).toHaveBeenCalledWith(ORCHESTRATION_WS_METHODS.subscribeShell, {});
    expect(host.statuses).toEqual(["connecting"]);
  });

  it("applies the snapshot to the host's store and goes live", async () => {
    const host = await setup();
    host.push(snapshotItem(5));
    expect(host.threadIds()).toEqual(["thread-1"]);
    expect(host.store.getState().threadsHydrated).toBe(true);
    expect(host.statuses.at(-1)).toBe("live");
  });

  it("buffers events that arrive before the snapshot and drops the ones it already covers", async () => {
    const host = await setup();
    host.push(threadUpserted(4, "covered")); // at or below the snapshot: dropped
    host.push(threadUpserted(7, "after")); // newer: kept
    expect(host.threadIds()).toEqual([]);

    host.push(snapshotItem(5));
    expect(host.threadIds()).toEqual(expect.arrayContaining(["thread-1", "after"]));
    expect(host.threadIds()).not.toContain("covered");
  });

  it("applies live events after the snapshot and ignores replayed ones", async () => {
    const host = await setup();
    host.push(snapshotItem(5));
    host.push(threadUpserted(6, "live"));
    host.push(threadUpserted(6, "replayed"));
    host.push(threadUpserted(3, "old"));
    expect(host.threadIds()).toContain("live");
    expect(host.threadIds()).not.toContain("replayed");
    expect(host.threadIds()).not.toContain("old");
  });

  it("goes stale when the transport closes, and keeps the host's data", async () => {
    const host = await setup();
    host.push(snapshotItem(5));
    host.state("closed");
    expect(host.statuses.at(-1)).toBe("stale");
    expect(host.threadIds()).toEqual(["thread-1"]);
  });

  it("goes stale while the transport reconnects to a host whose server is gone", async () => {
    const host = await setup();
    host.push(snapshotItem(5));
    host.state("connecting");
    expect(host.statuses.at(-1)).toBe("stale");
  });

  it("stops cleanly: nothing more is applied and the stored data stays", async () => {
    const host = await setup();
    host.push(snapshotItem(5));
    host.pump();
    host.push(threadUpserted(9, "late"));
    host.push(snapshotItem(12, []));
    expect(host.threadIds()).toEqual(["thread-1"]);
    expect(host.unsubscribe).toHaveBeenCalledTimes(1);
    expect(host.statuses.at(-1)).toBe("stale");
  });

  it("reports a failed stream start as stale with the reason", async () => {
    vi.resetModules();
    const { createHostStore } = await import("../store");
    const messages: (string | undefined)[] = [];
    createHostShellPump({
      store: createHostStore(hostA),
      transport: {
        subscribe: () => () => undefined,
        request: (async () => {
          throw new Error("no stream");
        }) as never,
        onStateChange: () => () => undefined,
      },
      onStatus: (_status, message) => messages.push(message),
    });
    await Promise.resolve();
    await Promise.resolve();
    expect(messages.at(-1)).toBe("no stream");
  });
});

describe("createHostShellPump background batching", () => {
  const known = ThreadId.makeUnsafe("thread-1");
  const renamed = (sequence: number, title: string) => {
    const item = threadUpserted(sequence, known) as Extract<
      OrchestrationShellStreamItem,
      { kind: "thread-upserted" }
    >;
    return { ...item, thread: { ...item.thread, title } };
  };
  const titles = (host: Awaited<ReturnType<typeof setup>>) => {
    const seen: (string | undefined)[] = [];
    host.store.subscribe((state) => seen.push(state.sidebarThreadSummaryById[known]?.title));
    return seen;
  };

  afterEach(() => {
    vi.useRealTimers();
    draftCalls.drafts = {};
  });

  it("writes each host's burst once, into that host's store only", async () => {
    vi.useFakeTimers();
    const first = await setup();
    const second = await setup(sshHostId("b2c3d4e5"));
    first.push(snapshotItem(5));
    second.push(snapshotItem(5));
    const firstTitles = titles(first);
    const secondTitles = titles(second);
    first.push(renamed(6, "A6"));
    second.push(renamed(6, "B6"));
    vi.advanceTimersByTime(5);
    first.push(renamed(7, "A7"));
    expect(firstTitles).toEqual([]);
    vi.advanceTimersByTime(11);
    expect(firstTitles).toEqual(["A7"]);
    expect(secondTitles).toEqual(["B6"]);
  });

  it("never holds back a thread on screen or a draft being promoted", async () => {
    vi.useFakeTimers();
    const host = await setup();
    host.push(snapshotItem(5));
    const seen = titles(host);
    host.push(renamed(6, "waiting"));
    // Opening the thread brings its store row up to date before its detail arrives.
    retainRemoteHostThreadDetail(hostA, known);
    try {
      expect(seen).toEqual(["waiting"]);
      host.push(renamed(7, "on screen"));
      expect(seen.at(-1)).toBe("on screen");
    } finally {
      releaseRemoteHostThreadDetail(hostA, known, host.store);
    }
    draftCalls.drafts = { [scopeThread(hostA, known)]: {} };
    host.push(renamed(8, "draft"));
    expect(seen.at(-1)).toBe("draft");
  });

  it("loses nothing when the host drops, reconnects or is stopped", async () => {
    vi.useFakeTimers();
    const host = await setup();
    host.push(snapshotItem(5));
    const seen = titles(host);
    host.push(renamed(6, "before drop"));
    host.state("connecting");
    expect(seen).toEqual(["before drop"]);
    host.push(renamed(8, "after reconnect"));
    host.push(snapshotItem(7));
    expect(host.store.getState().sidebarThreadSummaryById[known]?.title).toBe("after reconnect");
    host.push(renamed(9, "before stop"));
    host.pump();
    expect(host.store.getState().sidebarThreadSummaryById[known]?.title).toBe("before stop");
    expect(vi.getTimerCount()).toBe(0);
  });
});

describe("createHostShellPump draft promotion", () => {
  it("settles this host's drafts once its server has the thread", async () => {
    draftCalls.marked.length = 0;
    draftCalls.finalized.length = 0;
    const host = await setup();
    host.push(snapshotItem(5));
    host.push(threadUpserted(6, "promoted"));
    expect(draftCalls.marked).toEqual([
      [hostA, ["thread-1"]],
      [hostA, ["promoted"]],
    ]);
    // Neither thread has a turn or session yet, so their drafts are not finalized.
    expect(draftCalls.finalized).toEqual([
      [hostA, []],
      [hostA, []],
    ]);
  });
});
