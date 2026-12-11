import { describe, expect, it } from "vitest";

import { evaluateThreadContextPressure } from "./contextPressure.ts";

describe("agentGateway/contextPressure", () => {
  it("returns null when no context-window.updated activity is present", () => {
    expect(evaluateThreadContextPressure([])).toBeNull();
    expect(
      evaluateThreadContextPressure([{ kind: "tool.completed", payload: { ok: true } }]),
    ).toBeNull();
  });

  it("reports usage below 70% without suggesting fork-continue", () => {
    const pressure = evaluateThreadContextPressure([
      { kind: "context-window.updated", payload: { usedTokens: 69_000, maxTokens: 100_000 } },
    ]);
    expect(pressure).toEqual({
      usedPercent: 69,
      thresholdPercent: 70,
      suggestForkContinue: false,
    });
  });

  it("suggests direct saint_fork_continue at >= 70% when directly visible", () => {
    const pressure = evaluateThreadContextPressure(
      [{ kind: "context-window.updated", payload: { usedPercent: 74.5 } }],
      { forkContinueAvailable: true, viaToolDispatch: false },
    );
    expect(pressure?.usedPercent).toBe(74.5);
    expect(pressure?.suggestForkContinue).toBe(true);
    expect(pressure?.hint).toContain('saint_fork_continue({ reason: "context full" })');
    expect(pressure?.hint).not.toContain("saint_tool_call");
  });

  it("suggests saint_tool_call dispatch when flow group is hidden", () => {
    const pressure = evaluateThreadContextPressure(
      [{ kind: "context-window.updated", payload: { usedTokens: 150_000, maxTokens: 200_000 } }],
      { forkContinueAvailable: true, viaToolDispatch: true },
    );
    expect(pressure?.usedPercent).toBe(75);
    expect(pressure?.suggestForkContinue).toBe(true);
    expect(pressure?.hint).toContain(
      'saint_tool_call({ name: "saint_fork_continue", arguments: { reason: "context full" } })',
    );
  });

  it("suppresses suggestion for providers that compact automatically", () => {
    expect(
      evaluateThreadContextPressure([
        {
          kind: "context-window.updated",
          payload: { usedPercent: 88, compactsAutomatically: true },
        },
      ]),
    ).toBeNull();
  });

  it("suppresses suggestion when fork-continue is unavailable for the caller", () => {
    const pressure = evaluateThreadContextPressure(
      [{ kind: "context-window.updated", payload: { usedPercent: 85 } }],
      { forkContinueAvailable: false },
    );
    expect(pressure).toEqual({
      usedPercent: 85,
      thresholdPercent: 70,
      suggestForkContinue: false,
    });
  });

  it("treats a newer completed context-compaction as resetting older fill samples", () => {
    // Newest-first ordering (matches ThreadDiagnosticsQuery.listActivities)
    expect(
      evaluateThreadContextPressure([
        { kind: "context-compaction", tone: "info", payload: { status: "completed" } },
        { kind: "context-window.updated", payload: { usedPercent: 92 } },
      ]),
    ).toBeNull();

    // Failed compaction does NOT clear the high-pressure reading
    const afterFailed = evaluateThreadContextPressure([
      { kind: "context-compaction", tone: "error", payload: { status: "failed" } },
      { kind: "context-window.updated", payload: { usedPercent: 92 } },
    ]);
    expect(afterFailed?.suggestForkContinue).toBe(true);
    expect(afterFailed?.usedPercent).toBe(92);
  });
});
