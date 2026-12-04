import { describe, expect, it } from "vitest";

import type { ContextWindowSnapshot } from "~/lib/contextWindow";

import {
  buildAppSlashCommandResult,
  providerHandlesSlashCommandsInApp,
} from "./appSlashCommands.logic";

const BASE = {
  args: "",
  provider: "antigravity" as const,
  capturedAt: "2026-12-04T05:00:00.000Z",
  contextWindow: {
    usedTokens: 25_930,
    maxTokens: 1_048_576,
    usedPercentage: 2.47,
  } as unknown as ContextWindowSnapshot,
  model: "Model A",
  effort: "high",
  configRows: [{ key: "model", value: "Model A" }],
};

describe("buildAppSlashCommandResult", () => {
  it("snapshots quota rows, credits and Saint-computed contributions for /quota", () => {
    const result = buildAppSlashCommandResult({
      ...BASE,
      command: "quota",
      usageSnapshot: {
        provider: "antigravity",
        updatedAt: "2026-12-04T05:00:00.000Z",
        limits: [
          { window: "5h", usedPercent: 2, windowDurationMins: 300 },
          { window: "Weekly", usedPercent: 98, windowDurationMins: 10_080 },
        ],
        usageLines: [{ label: "Credits", value: "0" }],
        source: "test",
        status: "ok",
      } as never,
      contributions: {
        generatedAt: "2026-12-04T05:00:00.000Z",
        provider: "antigravity",
        windows: [
          {
            window: "24h",
            turnCount: 4,
            sessionCount: 2,
            longSessionPercent: 0,
            highContextPercent: 25,
            peakConcurrentSessions: 2,
            topProjects: [{ name: "project-a", percent: 100, count: 4 }],
            topModels: [],
          },
        ],
      } as never,
    });
    expect(result.usage?.rows.map((row) => [row.label, row.remainingPercent])).toEqual([
      ["5h", 98],
      ["Weekly", 2],
    ]);
    expect(result.usage?.usageLines).toEqual([{ label: "Credits", value: "0" }]);
    expect(result.usage?.contributions?.[0]?.topProjects).toEqual([
      { name: "project-a", percent: 100 },
    ]);
    expect(result.context).toEqual({
      usedTokens: 25_930,
      maxTokens: 1_048_576,
      usedPercent: 2.47,
      model: "Model A",
    });
  });

  it("records the model and effort for /model and the command list for /help", () => {
    expect(buildAppSlashCommandResult({ ...BASE, command: "model" }).model).toEqual({
      model: "Model A",
      effort: "high",
    });
    expect(
      buildAppSlashCommandResult({ ...BASE, command: "help" }).help?.commands.map((c) => c.name),
    ).toContain("usage");
  });

  it("only answers in the app for Antigravity", () => {
    expect(providerHandlesSlashCommandsInApp("antigravity")).toBe(true);
    expect(providerHandlesSlashCommandsInApp("claudeAgent")).toBe(false);
    expect(providerHandlesSlashCommandsInApp(null)).toBe(false);
  });
});
