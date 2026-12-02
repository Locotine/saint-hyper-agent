import { describe, expect, it } from "vitest";

import { isSameContextInspectionScope } from "./useThreadContextInspection";

describe("isSameContextInspectionScope", () => {
  it("matches only across usageRevision updates for the same local thread and provider", () => {
    const prev = ["provider", "contextUsage", "claudeAgent", "thread-1", "rev-1"];
    expect(
      isSameContextInspectionScope(prev, [
        "provider",
        "contextUsage",
        "claudeAgent",
        "thread-1",
        "rev-2",
      ]),
    ).toBe(true);
    expect(
      isSameContextInspectionScope(prev, [
        "provider",
        "contextUsage",
        "claudeAgent",
        "thread-2",
        "rev-1",
      ]),
    ).toBe(false);
    expect(
      isSameContextInspectionScope(prev, [
        "provider",
        "contextUsage",
        "antigravity",
        "thread-1",
        "rev-1",
      ]),
    ).toBe(false);
  });

  it("distinguishes remote hosts and local vs remote scopes", () => {
    const remoteA = ["provider", "contextUsage", "claudeAgent", "thread-1", "rev-1", "host-a"];
    expect(
      isSameContextInspectionScope(remoteA, [
        "provider",
        "contextUsage",
        "claudeAgent",
        "thread-1",
        "rev-2",
        "host-a",
      ]),
    ).toBe(true);
    expect(
      isSameContextInspectionScope(remoteA, [
        "provider",
        "contextUsage",
        "claudeAgent",
        "thread-1",
        "rev-2",
        "host-b",
      ]),
    ).toBe(false);
    expect(
      isSameContextInspectionScope(remoteA, [
        "provider",
        "contextUsage",
        "claudeAgent",
        "thread-1",
        "rev-2",
      ]),
    ).toBe(false);
  });
});
