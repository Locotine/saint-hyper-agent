import { describe, expect, it } from "vitest";

import { shouldAskForSuggestion } from "./usePromptSuggestion";

describe("shouldAskForSuggestion", () => {
  const now = Date.parse("2026-12-25T12:00:00.000Z");
  it.each([
    [null, false],
    [{ state: "completed", completedAt: "2026-12-25T11:59:00.000Z" }, true],
    [{ state: "completed", completedAt: "2026-12-25T11:00:00.000Z" }, false],
    [{ state: "completed", completedAt: null }, false],
    [{ state: "interrupted", completedAt: "2026-12-25T11:59:00.000Z" }, false],
    [{ state: "error", completedAt: "2026-12-25T11:59:00.000Z" }, false],
  ])("%j: %s", (turn, asked) => {
    expect(shouldAskForSuggestion({ turn, now })).toBe(asked);
  });
});
