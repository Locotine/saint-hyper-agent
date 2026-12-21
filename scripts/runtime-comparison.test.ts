import { assert, describe, it } from "@effect/vitest";

import { comparableRuntimeValues } from "./lib/runtime-comparison.ts";

describe("runtime value conformance", () => {
  it("replaces per-run values by kind and keeps everything else", () => {
    assert.deepEqual(
      comparableRuntimeValues({
        server: { pid: 41, label: "dev" },
        rows: [{ ppid: 7, commitSha: "a".repeat(40) }],
        mtimeMs: 1797847901109.9,
        totals: { agentWorkMs: 69, idleMs: 3 },
        slot: { agentWorkMs: 0 },
        note: { commitSha: "not-a-sha", pid: "41" },
      }),
      {
        server: { pid: "<pid>", label: "dev" },
        rows: [{ ppid: "<pid>", commitSha: "<commit-sha>" }],
        mtimeMs: "<epoch-ms>",
        totals: { agentWorkMs: "<work-ms>", idleMs: 3 },
        slot: { agentWorkMs: 0 },
        note: { commitSha: "not-a-sha", pid: "41" },
      },
    );
  });
});
