import { describe, expect, it } from "vitest";

import { collectSubagentDescendants, createSubagentDescendantCollector } from "./threadHierarchy";

function thread(id: string, parentThreadId?: string | null) {
  return { id, parentThreadId: parentThreadId ?? null };
}

describe("createSubagentDescendantCollector", () => {
  it("reads the list once for any number of roots", () => {
    let parentReads = 0;
    const threads = ["a", "b", "c"].flatMap((root) => [
      thread(root),
      {
        id: `${root}-child`,
        get parentThreadId() {
          parentReads += 1;
          return root;
        },
      },
    ]);
    const collect = createSubagentDescendantCollector(threads);

    expect(["a", "b", "c"].map((root) => collect(root).map((entry) => entry.id))).toEqual([
      ["a-child"],
      ["b-child"],
      ["c-child"],
    ]);
    expect(parentReads).toBe(3);
  });
});

describe("collectSubagentDescendants", () => {
  it("collects nested descendants breadth-first and excludes the root", () => {
    const threads = [
      thread("root"),
      thread("child-a", "root"),
      thread("grandchild", "child-a"),
      thread("child-b", "root"),
      thread("unrelated"),
      thread("unrelated-child", "unrelated"),
    ];

    expect(collectSubagentDescendants(threads, "root").map((entry) => entry.id)).toEqual([
      "child-a",
      "child-b",
      "grandchild",
    ]);
  });

  it("survives cyclic and self-referential linkage", () => {
    const threads = [
      thread("root"),
      thread("child", "root"),
      // Corrupted rows: the root claims the child as its parent, and a thread points at itself.
      { id: "root", parentThreadId: "child" },
      thread("self", "self"),
    ];

    expect(collectSubagentDescendants(threads, "root").map((entry) => entry.id)).toEqual(["child"]);
  });
});
