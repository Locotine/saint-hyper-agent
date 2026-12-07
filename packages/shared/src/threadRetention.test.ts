import { ThreadId } from "@saint/contracts";
import { describe, expect, it } from "vitest";

import {
  getRetentionArchiveRootIds,
  getThreadLastActivityMs,
  THREAD_RETENTION_UNUSED_DAYS,
  THREAD_RETENTION_UNUSED_MS,
  type RetentionThreadCandidate,
} from "./threadRetention";

function candidate(overrides: Partial<RetentionThreadCandidate> = {}): RetentionThreadCandidate {
  return {
    id: ThreadId.makeUnsafe("thread-1"),
    createdAt: "2026-04-01T00:00:00.000Z",
    updatedAt: "2026-04-01T00:00:00.000Z",
    latestUserMessageAt: null,
    archivedAt: null,
    deletedAt: null,
    ...overrides,
  };
}

describe("shared threadRetention", () => {
  it("uses a 7-day inactivity cutoff", () => {
    expect(THREAD_RETENTION_UNUSED_DAYS).toBe(7);
    expect(THREAD_RETENTION_UNUSED_MS).toBe(7 * 24 * 60 * 60 * 1000);
  });

  it("picks the newest valid activity timestamp across latestUserMessageAt, updatedAt, and createdAt", () => {
    const t = candidate({
      createdAt: "2026-04-10T00:00:00.000Z",
      updatedAt: "2026-04-15T00:00:00.000Z",
      latestUserMessageAt: "2026-04-02T00:00:00.000Z",
    });
    expect(getThreadLastActivityMs(t)).toBe(Date.parse("2026-04-15T00:00:00.000Z"));
  });

  it("excludes recent, archived, deleted, pinned, snoozed, protected, and busy threads", () => {
    const nowMs = Date.parse("2026-04-20T00:00:00.000Z");
    const oldIso = new Date(nowMs - THREAD_RETENTION_UNUSED_MS - 1_000).toISOString();
    const recentIso = new Date(nowMs - THREAD_RETENTION_UNUSED_MS + 1_000).toISOString();
    const protectedId = ThreadId.makeUnsafe("protected");

    const roots = getRetentionArchiveRootIds(
      [
        candidate({ id: ThreadId.makeUnsafe("eligible"), createdAt: oldIso, updatedAt: oldIso }),
        candidate({
          id: ThreadId.makeUnsafe("recent"),
          createdAt: recentIso,
          updatedAt: recentIso,
        }),
        candidate({
          id: ThreadId.makeUnsafe("archived"),
          createdAt: oldIso,
          updatedAt: oldIso,
          archivedAt: oldIso,
        }),
        candidate({
          id: ThreadId.makeUnsafe("deleted"),
          createdAt: oldIso,
          updatedAt: oldIso,
          deletedAt: oldIso,
        }),
        candidate({
          id: ThreadId.makeUnsafe("pinned"),
          createdAt: oldIso,
          updatedAt: oldIso,
          isPinned: true,
        }),
        candidate({
          id: ThreadId.makeUnsafe("snoozed"),
          createdAt: oldIso,
          updatedAt: oldIso,
          snoozedUntil: "2026-05-01T00:00:00.000Z",
        }),
        candidate({ id: protectedId, createdAt: oldIso, updatedAt: oldIso }),
        candidate({
          id: ThreadId.makeUnsafe("connecting"),
          createdAt: oldIso,
          updatedAt: oldIso,
          session: { status: "connecting" },
        }),
        candidate({
          id: ThreadId.makeUnsafe("orchestration-running"),
          createdAt: oldIso,
          updatedAt: oldIso,
          session: { orchestrationStatus: "running" },
        }),
        candidate({
          id: ThreadId.makeUnsafe("tail-work"),
          createdAt: oldIso,
          updatedAt: oldIso,
          hasLiveTailWork: true,
        }),
      ],
      nowMs,
      new Set([protectedId]),
    );

    expect(roots).toEqual([ThreadId.makeUnsafe("eligible")]);
  });

  it("only archives a parent root when its entire active subagent subtree is eligible", () => {
    const nowMs = Date.parse("2026-04-20T00:00:00.000Z");
    const oldIso = new Date(nowMs - THREAD_RETENTION_UNUSED_MS - 1_000).toISOString();
    const recentIso = new Date(nowMs - THREAD_RETENTION_UNUSED_MS + 1_000).toISOString();

    const oldParent = ThreadId.makeUnsafe("old-parent");
    const oldChild = ThreadId.makeUnsafe("old-child");
    const blockedParent = ThreadId.makeUnsafe("blocked-parent");
    const recentChild = ThreadId.makeUnsafe("recent-child");

    const roots = getRetentionArchiveRootIds(
      [
        candidate({ id: oldParent, createdAt: oldIso, updatedAt: oldIso }),
        candidate({
          id: oldChild,
          parentThreadId: oldParent,
          createdAt: oldIso,
          updatedAt: oldIso,
        }),
        candidate({ id: blockedParent, createdAt: oldIso, updatedAt: oldIso }),
        candidate({
          id: recentChild,
          parentThreadId: blockedParent,
          createdAt: recentIso,
          updatedAt: recentIso,
        }),
      ],
      nowMs,
    );

    expect(roots).toEqual([oldParent]);
  });
});
