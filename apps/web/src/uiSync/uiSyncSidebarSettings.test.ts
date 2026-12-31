import { describe, expect, it } from "vitest";

import { changedSidebarSettings } from "./uiSyncSidebarSettings";

describe("changedSidebarSettings", () => {
  const previous = { showChatsSection: true, learnAutomationIds: [] as string[] };

  it("sends only what changed, so a phone's empty lesson list stays its own", () => {
    expect(changedSidebarSettings(previous, { ...previous, showChatsSection: false })).toEqual({
      showChatsSection: false,
    });
    expect(changedSidebarSettings(previous, { ...previous, learnAutomationIds: ["a"] })).toEqual({
      learnAutomationIds: ["a"],
    });
  });

  it("has nothing to send when the values are equal", () => {
    expect(changedSidebarSettings(previous, { ...previous, learnAutomationIds: [] })).toBeNull();
  });
});
