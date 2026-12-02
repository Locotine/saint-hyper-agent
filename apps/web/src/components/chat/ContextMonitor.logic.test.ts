import { describe, expect, it } from "vitest";
import type { ProviderGetContextUsageResult } from "@saint/contracts";
import type { ContextWindowSnapshot } from "~/lib/contextWindow";
import { deriveContextMonitorViewModel, formatContextMonitorTokens } from "./ContextMonitor.logic";

function makeSnapshot(overrides: Partial<ContextWindowSnapshot> = {}): ContextWindowSnapshot {
  return {
    claudeCache: null,
    usedTokens: 104_100,
    usedPercent: 10.4,
    totalProcessedTokens: null,
    tokenAccountingVersion: null,
    maxTokens: 1_000_000,
    rawMaxTokens: 1_000_000,
    autoCompactThreshold: 967_000,
    remainingTokens: 895_900,
    usedPercentage: 10.4,
    remainingPercentage: 89.6,
    inputTokens: 90_000,
    cachedInputTokens: 60_000,
    outputTokens: 14_100,
    reasoningOutputTokens: 2_100,
    lastUsedTokens: 104_100,
    lastInputTokens: 90_000,
    lastCachedInputTokens: 60_000,
    lastOutputTokens: 14_100,
    lastReasoningOutputTokens: 2_100,
    toolUses: null,
    durationMs: null,
    compactsAutomatically: true,
    contextCategories: null,
    mcpToolCount: null,
    customAgentCount: null,
    skillCount: null,
    memoryFileCount: null,
    updatedAt: "2026-12-02T00:00:00.000Z",
    ...overrides,
  };
}

describe("ContextMonitor.logic", () => {
  it("formats token counts in compact uppercase units matching the Context Monitor UI", () => {
    expect(formatContextMonitorTokens(0)).toBe("0");
    expect(formatContextMonitorTokens(142)).toBe("142");
    expect(formatContextMonitorTokens(3_600)).toBe("3.6K");
    expect(formatContextMonitorTokens(33_000)).toBe("33K");
    expect(formatContextMonitorTokens(104_100)).toBe("104.1K");
    expect(formatContextMonitorTokens(862_400)).toBe("862.4K");
    expect(formatContextMonitorTokens(1_000_000)).toBe("1M");
  });

  it("derives segmented categories, buffer, free space, deferred rows, and counts from live Claude inspection", () => {
    const liveInspection: ProviderGetContextUsageResult = {
      supported: true,
      live: true,
      provider: "claudeAgent",
      model: "claude-opus-4-6[1m]",
      totalTokens: 104_100,
      maxTokens: 967_000,
      rawMaxTokens: 1_000_000,
      autoCompactThreshold: 967_000,
      percentage: 10.4,
      isAutoCompactEnabled: true,
      categories: [
        { name: "Messages", tokens: 37_600, kind: "used", color: "blue" },
        { name: "System tools", tokens: 28_200, kind: "used", color: "orange" },
        { name: "MCP tools", tokens: 15_100, kind: "used", color: "emerald" },
        { name: "System prompt", tokens: 10_100, kind: "used", color: "yellow" },
        { name: "Skills", tokens: 9_900, kind: "used", color: "gray" },
        { name: "MCP server instructions", tokens: 3_600, kind: "used", color: "gray" },
        { name: "Custom agents", tokens: 142, kind: "used", color: "gray" },
        { name: "Autocompact buffer", tokens: 33_000, kind: "buffer", color: "gray" },
        { name: "Free space", tokens: 862_400, kind: "free", color: "darkGray" },
        {
          name: "MCP tools (deferred)",
          tokens: 201_000,
          kind: "deferred",
          isDeferred: true,
          color: "gray",
        },
        {
          name: "System tools (deferred)",
          tokens: 26_200,
          kind: "deferred",
          isDeferred: true,
          color: "gray",
        },
      ],
      mcpTools: [
        { name: "tool_small", serverName: "srv", tokens: 100, isLoaded: true },
        { name: "tool_big", serverName: "srv", tokens: 900, isLoaded: false },
      ],
      deferredBuiltinTools: [{ name: "WebFetch", tokens: 800, isLoaded: false }],
      systemTools: [{ name: "Bash", tokens: 4_000 }],
      systemPromptSections: [{ name: "Base prompt", tokens: 6_000 }],
      memoryFiles: [{ path: "CLAUDE.md", type: "Project", tokens: 1_200 }],
      agents: [{ agentType: "Explore", source: "built-in", tokens: 142 }],
      skills: {
        totalSkills: 10,
        includedSkills: 4,
        tokens: 9_900,
        skillFrontmatter: [{ name: "audit", source: "user", tokens: 500 }],
      },
    };

    const vm = deriveContextMonitorViewModel({
      usage: makeSnapshot(),
      liveInspection,
      provider: "claudeAgent",
    });

    expect(vm.usedPercentLabel).toBe("10% used");
    expect(vm.ratioLabel).toBe("104.1K / 1M");
    expect(vm.usedRows.map((row) => row.name)).toEqual([
      "Messages",
      "System tools",
      "MCP tools",
      "System prompt",
      "Skills",
      "MCP server instructions",
      "Custom agents",
    ]);
    expect(vm.reserveAndDeferredRows.map((row) => [row.name, row.percentLabel])).toEqual([
      ["Autocompact buffer", "3.3%"],
      ["Free space", "86.2%"],
      ["MCP tools (deferred)", "—"],
      ["System tools (deferred)", "—"],
    ]);
    expect(vm.barSegments.length).toBe(8); // 7 used + 1 buffer
    expect(vm.mcpToolCount).toBe(2);
    expect(vm.mcpTools[0]?.name).toBe("tool_big");
    expect(vm.customAgentCount).toBe(1);
    expect(vm.isLiveBreakdown).toBe(true);
  });

  it("falls back to token-composition rows for non-Claude providers without category metadata", () => {
    const vm = deriveContextMonitorViewModel({
      usage: makeSnapshot({
        usedTokens: 104_100,
        maxTokens: 200_000,
        rawMaxTokens: null,
        usedPercentage: 52.05,
        lastInputTokens: 90_000,
        lastCachedInputTokens: 60_000,
        lastOutputTokens: 14_100,
        lastReasoningOutputTokens: 2_100,
      }),
      provider: "codex",
    });

    expect(vm.usedPercentLabel).toBe("52% used");
    expect(vm.ratioLabel).toBe("104.1K / 200K");
    expect(vm.usedRows.map((row) => [row.name, row.tokens])).toEqual([
      ["Fresh input", 30_000],
      ["Cached input", 60_000],
      ["Output", 12_000],
      ["Reasoning", 2_100],
    ]);
    expect(vm.reserveAndDeferredRows.map((row) => [row.name, row.tokens])).toEqual([
      ["Free space", 95_900],
    ]);
    expect(vm.isLiveBreakdown).toBe(false);
  });
});
