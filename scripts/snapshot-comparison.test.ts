import { assert, describe, it } from "@effect/vitest";

import { comparableProjectOrder } from "./lib/snapshot-comparison.ts";

const at = "2026-01-01T00:00:00.000Z";
const later = "2026-01-01T00:00:01.000Z";

describe("snapshot conformance", () => {
  it("orders projects created in the same millisecond and keeps other orders", () => {
    const hub = { createdAt: at, kind: "group", title: "Hub" };
    const project = { createdAt: at, kind: "project", title: "Conformance" };
    const newer = { createdAt: later, kind: "project", title: "Newer" };
    assert.deepEqual(comparableProjectOrder({ snapshot: { projects: [project, hub, newer] } }), {
      snapshot: { projects: [hub, project, newer] },
    });
    assert.deepEqual(comparableProjectOrder({ projects: [newer, hub] }), {
      projects: [newer, hub],
    });
  });
});
