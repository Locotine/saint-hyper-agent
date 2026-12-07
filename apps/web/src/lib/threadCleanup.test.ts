import { ThreadId } from "@saint/contracts";
import { LOCAL_HOST_ID, scopeThread, sshHostId } from "@saint/shared/hostId";
import { describe, expect, it, vi } from "vitest";

import type { AppState } from "~/storeState";
import {
  cleanUpInactiveThreadsAcrossHosts,
  formatCleanupStatusSummary,
  summarizeCleanupCandidates,
  THREAD_RETENTION_UNUSED_MS,
  type CleanupHostTarget,
} from "./threadCleanup";

const NOW_MS = Date.parse("2026-12-07T12:00:00.000Z");
const OLD_ISO = new Date(NOW_MS - THREAD_RETENTION_UNUSED_MS - 60_000).toISOString();
const RECENT_ISO = new Date(NOW_MS - 2 * 24 * 60 * 60 * 1000).toISOString();

function makeState(threads: Array<Record<string, unknown>>): AppState {
  return {
    spaces: [],
    projects: [],
    sidebarThreadSummaryById: {},
    threadsHydrated: true,
    threadIds: threads.map((t) => t.id as ThreadId),
    threadShellById: Object.fromEntries(threads.map((t) => [t.id, t])),
  } as unknown as AppState;
}

describe("threadCleanup", () => {
  it("summarizes eligible >7-day threads across local and remote hosts while respecting pinned threads", () => {
    const remoteHostId = sshHostId("a1b2c3d4");
    const localPinnedId = ThreadId.makeUnsafe("local-pinned");
    const localState = makeState([
      { id: ThreadId.makeUnsafe("local-old"), createdAt: OLD_ISO, updatedAt: OLD_ISO },
      { id: localPinnedId, createdAt: OLD_ISO, updatedAt: OLD_ISO },
      { id: ThreadId.makeUnsafe("local-recent"), createdAt: RECENT_ISO, updatedAt: RECENT_ISO },
      {
        id: ThreadId.makeUnsafe("local-archived"),
        createdAt: OLD_ISO,
        updatedAt: OLD_ISO,
        archivedAt: RECENT_ISO,
      },
    ]);
    const remoteState = makeState([
      { id: ThreadId.makeUnsafe("remote-old-1"), createdAt: OLD_ISO, updatedAt: OLD_ISO },
      { id: ThreadId.makeUnsafe("remote-old-2"), createdAt: OLD_ISO, updatedAt: OLD_ISO },
    ]);

    const summary = summarizeCleanupCandidates({
      hosts: [
        { hostId: LOCAL_HOST_ID, state: localState },
        { hostId: remoteHostId, state: remoteState },
      ],
      pinnedScopedIds: [scopeThread(LOCAL_HOST_ID, localPinnedId)],
      nowMs: NOW_MS,
    });

    expect(summary.localCount).toBe(1);
    expect(summary.remoteCount).toBe(2);
    expect(summary.totalCount).toBe(3);
    expect(formatCleanupStatusSummary(summary)).toBe(
      "3 threads older than 7 days ready to archive (1 Local · 2 Remote).",
    );
  });

  it("archives eligible threads across local and remote hosts after confirmation and skips automation targets", async () => {
    const remoteHostId = sshHostId("a1b2c3d4");
    const localDispatch = vi.fn(async () => ({ sequence: 1 }));
    const remoteDispatch = vi.fn(async () => ({ sequence: 2 }));
    const confirmDialog = vi.fn(async (_message: string) => true);

    const hosts: CleanupHostTarget[] = [
      {
        hostId: LOCAL_HOST_ID,
        label: "This computer",
        isRemote: false,
        api: {
          orchestration: {
            getShellSnapshot: async () =>
              ({
                threads: [
                  { id: ThreadId.makeUnsafe("local-old"), createdAt: OLD_ISO, updatedAt: OLD_ISO },
                  {
                    id: ThreadId.makeUnsafe("local-auto"),
                    createdAt: OLD_ISO,
                    updatedAt: OLD_ISO,
                  },
                  {
                    id: ThreadId.makeUnsafe("local-recent"),
                    createdAt: RECENT_ISO,
                    updatedAt: RECENT_ISO,
                  },
                ],
              }) as never,
            dispatchCommand: localDispatch as never,
          } as never,
          automation: {
            list: async () =>
              ({
                definitions: [
                  {
                    enabled: true,
                    mode: "heartbeat",
                    targetThreadId: ThreadId.makeUnsafe("local-auto"),
                  },
                ],
              }) as never,
          },
        },
      },
      {
        hostId: remoteHostId,
        label: "devbox",
        isRemote: true,
        api: {
          orchestration: {
            getShellSnapshot: async () =>
              ({
                threads: [
                  { id: ThreadId.makeUnsafe("remote-old"), createdAt: OLD_ISO, updatedAt: OLD_ISO },
                ],
              }) as never,
            dispatchCommand: remoteDispatch as never,
          } as never,
          automation: {
            list: async () => ({ definitions: [] }) as never,
          },
        },
      },
    ];

    const result = await cleanUpInactiveThreadsAcrossHosts({
      hosts,
      nowMs: NOW_MS,
      confirmDialog,
    });

    expect(confirmDialog).toHaveBeenCalledOnce();
    expect(confirmDialog.mock.calls[0]?.[0]).toContain(
      "Archive 2 inactive threads older than 7 days?",
    );
    expect(confirmDialog.mock.calls[0]?.[0]).toContain("Local: 1 thread");
    expect(confirmDialog.mock.calls[0]?.[0]).toContain("Remote (devbox): 1 thread");

    expect(result.status).toBe("completed");
    expect(result.archivedCount).toBe(2);
    expect(result.failedHosts).toEqual([]);
    expect(localDispatch).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({
        type: "thread.archive",
        threadId: ThreadId.makeUnsafe("local-old"),
      }),
    );
    expect(remoteDispatch).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({
        type: "thread.archive",
        threadId: ThreadId.makeUnsafe("remote-old"),
      }),
    );
  });

  it("does not archive anything when confirmation is cancelled", async () => {
    const dispatchCommand = vi.fn(async () => ({ sequence: 1 }));
    const result = await cleanUpInactiveThreadsAcrossHosts({
      hosts: [
        {
          hostId: LOCAL_HOST_ID,
          label: "This computer",
          isRemote: false,
          api: {
            orchestration: {
              getShellSnapshot: async () =>
                ({
                  threads: [
                    { id: ThreadId.makeUnsafe("old-1"), createdAt: OLD_ISO, updatedAt: OLD_ISO },
                  ],
                }) as never,
              dispatchCommand: dispatchCommand as never,
            } as never,
          },
        },
      ],
      nowMs: NOW_MS,
      confirmDialog: async () => false,
    });

    expect(result.status).toBe("cancelled");
    expect(result.archivedCount).toBe(0);
    expect(dispatchCommand).not.toHaveBeenCalled();
  });

  it("records unreachable hosts without blocking cleanup on reachable hosts", async () => {
    const remoteHostId = sshHostId("a1b2c3d4");
    const localDispatch = vi.fn(async () => ({ sequence: 1 }));

    const result = await cleanUpInactiveThreadsAcrossHosts({
      hosts: [
        {
          hostId: LOCAL_HOST_ID,
          label: "This computer",
          isRemote: false,
          api: {
            orchestration: {
              getShellSnapshot: async () =>
                ({
                  threads: [
                    {
                      id: ThreadId.makeUnsafe("local-old"),
                      createdAt: OLD_ISO,
                      updatedAt: OLD_ISO,
                    },
                  ],
                }) as never,
              dispatchCommand: localDispatch as never,
            } as never,
          },
        },
        {
          hostId: remoteHostId,
          label: "offline-box",
          isRemote: true,
          api: {
            orchestration: {
              getShellSnapshot: async () => {
                throw new Error("Host offline");
              },
            } as never,
          },
        },
      ],
      nowMs: NOW_MS,
      confirmDialog: async () => true,
    });

    expect(result.status).toBe("completed");
    expect(result.archivedCount).toBe(1);
    expect(result.failedHosts).toEqual([
      {
        hostId: remoteHostId,
        hostLabel: "offline-box",
        error: "Host offline",
      },
    ]);
  });
});
