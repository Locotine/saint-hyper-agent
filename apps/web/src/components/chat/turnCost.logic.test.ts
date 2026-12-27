import { TurnId } from "@saint/contracts";
import { describe, expect, it } from "vitest";

import { describeTurnCost, recordTurnCost, type TurnCost } from "./turnCost.logic";

const turnId = TurnId.makeUnsafe("turn-1");

function costOf(...activities: ReadonlyArray<readonly [kind: string, payload: unknown]>) {
  const costs = new Map<TurnId, TurnCost>();
  for (const [kind, payload] of activities) {
    recordTurnCost(costs, { kind, payload, turnId } as Parameters<typeof recordTurnCost>[1]);
  }
  return costs.get(turnId);
}

describe("turn cost", () => {
  it("splits a Claude turn between the main chat, its subagents and the suggestion", () => {
    const cost = costOf(
      ["turn.completed", { totalCostUsd: 0.4, mainLoopCostUsd: 0.3, mainLoopTokens: 9_000 }],
      ["turn.suggestion-cost", { totalCostUsd: 0.02 }],
    )!;
    const described = describeTurnCost(cost)!;
    expect(described.label).toBe("$0.42");
    expect(described.estimated).toBe(true);
    expect(described.parts).toEqual([
      { name: "Main chat", value: "≈ $0.30" },
      { name: "Subagents", value: "≈ $0.10" },
      { name: "Suggestion", value: "$0.020" },
    ]);
  });

  it("states the price as reported when no subagent ran", () => {
    const described = describeTurnCost(costOf(["turn.completed", { totalCostUsd: 0.12 }])!)!;
    expect(described).toEqual({
      label: "$0.12",
      parts: [{ name: "Main chat", value: "$0.12" }],
      estimated: false,
    });
  });

  it("shows tokens when the provider gives no price", () => {
    const cost = costOf(
      ["context-window.updated", { usedTokens: 90_000, turnTokens: 4_000 }],
      ["context-window.updated", { usedTokens: 95_000, turnTokens: 12_000 }],
      ["turn.completed", { state: "completed" }],
    )!;
    expect(describeTurnCost(cost)).toMatchObject({ label: "12k tokens", parts: [] });
  });

  it("says nothing without a reading, or with the price of a suggestion alone", () => {
    expect(costOf(["turn.completed", { totalCostUsd: 0 }], ["tool.completed", null])).toBe(
      undefined,
    );
    expect(describeTurnCost(costOf(["turn.suggestion-cost", { totalCostUsd: 0.01 }])!)).toBeNull();
  });
});
