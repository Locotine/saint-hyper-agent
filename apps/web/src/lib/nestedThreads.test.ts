import { describe, expect, it } from "vitest";

import {
  agentThreadParents,
  groupNestedThreads,
  nestedThreadsSummaryLabel,
  summarizeNestedThreads,
} from "./nestedThreads";

const thread = (id: string, parentThreadId: string | null, extra: object = {}) => ({
  id,
  parentThreadId,
  ...extra,
});

describe("nested threads", () => {
  it("groups live children under their parent, oldest first", () => {
    const grouped = groupNestedThreads([
      thread("p", null),
      thread("b", "p", { createdAt: "2" }),
      thread("a", "p", { createdAt: "1" }),
      thread("gone", "p", { archivedAt: "3" }),
    ]);
    expect(grouped.get("p")?.map((entry) => entry.id)).toEqual(["a", "b"]);
  });

  it("puts a thread an agent opened under its opener, whatever its provider", () => {
    const listed = (id: string, createdAt: string, extra: object = {}) => ({
      ...thread(id, null, extra),
      projectId: "one",
      createdAt,
      ...extra,
    });
    const openedBy = (sourceThreadId: string) => ({ creationSource: "saint_mcp", sourceThreadId });
    const threads = [
      listed("claude", "1"),
      listed("codex", "2", openedBy("claude")),
      listed("gemini", "3", openedBy("codex")),
      listed("pinned", "3", { ...openedBy("claude"), isPinned: true }),
      listed("elsewhere", "3", { ...openedBy("claude"), projectId: "two" }),
      listed("orphan", "3", openedBy("gone")),
      listed("forked", "3", { creationSource: "fork_continue", sourceThreadId: "claude" }),
      { ...listed("native", "4"), parentThreadId: "codex" },
    ];
    const parents = agentThreadParents(threads);
    expect([...parents]).toEqual([
      ["codex", "claude"],
      ["gemini", "codex"],
    ]);
    const grouped = groupNestedThreads(threads, parents);
    expect(grouped.get("codex")?.map((entry) => entry.id)).toEqual(["gemini", "native"]);
    expect(summarizeNestedThreads(grouped, "claude").count).toBe(3);
  });

  it("counts every nested session and the failed ones", () => {
    const grouped = groupNestedThreads([
      thread("a", "p", { session: { status: "error" } }),
      thread("b", "p", { latestTurn: { state: "completed" } }),
      thread("c", "a", { latestTurn: { state: "error" } }),
    ]);
    expect(summarizeNestedThreads(grouped, "p")).toEqual({ count: 3, failed: 2 });
    expect(nestedThreadsSummaryLabel({ count: 4, failed: 3 })).toBe("4 nested sessions · 3 failed");
    expect(nestedThreadsSummaryLabel({ count: 1, failed: 0 })).toBe("1 nested session");
  });
});
