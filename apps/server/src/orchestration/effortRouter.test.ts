import { describe, expect, it } from "vitest";

import { resolveAutoModelSelectionEffort } from "./effortRouter.ts";

describe("orchestration/effortRouter", () => {
  it("leaves non-auto selections and unsupported providers untouched", () => {
    const fixedClaude = {
      provider: "claudeAgent" as const,
      model: "claude-sonnet-5",
      options: { effort: "high" as const },
    };
    expect(resolveAutoModelSelectionEffort({ modelSelection: fixedClaude, prompt: "hi" })).toEqual({
      modelSelection: fixedClaude,
      routed: false,
    });

    const cursor = {
      provider: "cursor" as const,
      model: "composer-2",
      options: { reasoningEffort: "auto" },
    };
    expect(resolveAutoModelSelectionEffort({ modelSelection: cursor, prompt: "hi" })).toEqual({
      modelSelection: cursor,
      routed: false,
    });
  });

  it("routes Antigravity Gemini models dynamically across low/medium/high and xhigh on Neon/Hydrogen", () => {
    const carbon = {
      provider: "antigravity" as const,
      model: "Gemini 4 Carbon",
      options: { reasoningEffort: "auto" },
    };
    expect(
      resolveAutoModelSelectionEffort({
        modelSelection: carbon,
        prompt: "Fix the typo in README.md",
      }),
    ).toMatchObject({
      routed: true,
      resolvedEffort: "low",
      modelSelection: { options: { reasoningEffort: "low" } },
    });
    expect(
      resolveAutoModelSelectionEffort({
        modelSelection: carbon,
        prompt:
          "Audit the security architecture and refactor the multi-file concurrency deadlock across the workspace.",
        previousTurnFailed: true,
      }),
    ).toMatchObject({
      routed: true,
      resolvedEffort: "high",
      modelSelection: { options: { reasoningEffort: "high" } },
    });

    const neon = {
      provider: "antigravity" as const,
      model: "Gemini 4 Neon",
      options: { reasoningEffort: "auto" },
    };
    expect(
      resolveAutoModelSelectionEffort({
        modelSelection: neon,
        prompt:
          "Audit the security architecture and refactor the multi-file concurrency deadlock across the workspace.",
        previousTurnFailed: true,
      }),
    ).toMatchObject({
      routed: true,
      resolvedEffort: "xhigh",
      modelSelection: { options: { reasoningEffort: "xhigh" } },
    });
  });

  it("routes simple prompts to low, standard prompts to medium, and complex prompts to high", () => {
    const base = {
      provider: "claudeAgent" as const,
      model: "claude-sonnet-5",
      options: { effort: "auto" as const },
    };

    const simple = resolveAutoModelSelectionEffort({
      modelSelection: base,
      prompt: "Fix the typo in README.md",
    });
    expect(simple.routed).toBe(true);
    expect(simple.resolvedEffort).toBe("low");
    expect(simple.modelSelection).toMatchObject({ options: { effort: "low" } });

    const medium = resolveAutoModelSelectionEffort({
      modelSelection: base,
      prompt:
        "Add a helper function to parse CSV lines with quoted fields and wire unit tests covering escaped quotes and empty trailing columns.",
    });
    expect(medium.routed).toBe(true);
    expect(medium.resolvedEffort).toBe("medium");

    const complex = resolveAutoModelSelectionEffort({
      modelSelection: base,
      prompt:
        "Refactor the concurrency scheduler across packages/contracts and apps/server to eliminate the deadlock race condition, add benchmark measurements, and verify end-to-end recovery.",
    });
    expect(complex.routed).toBe(true);
    expect(complex.resolvedEffort).toBe("high");
  });

  it("escalates +1 cache-safe step after a failed previous turn or retry prompt, never using max", () => {
    const codexAuto = {
      provider: "codex" as const,
      model: "gpt-5.4",
      options: { reasoningEffort: "auto" },
    };

    const escalatedSimple = resolveAutoModelSelectionEffort({
      modelSelection: codexAuto,
      prompt: "Fix the typo in README.md",
      previousTurnFailed: true,
    });
    expect(escalatedSimple.resolvedEffort).toBe("medium");
    expect(escalatedSimple.reason).toBe("simple-task+escalated");

    const escalatedComplex = resolveAutoModelSelectionEffort({
      modelSelection: codexAuto,
      prompt:
        "Audit the security architecture and refactor the multi-file concurrency deadlock across the workspace.",
      previousTurnFailed: true,
    });
    expect(escalatedComplex.resolvedEffort).toBe("xhigh");
    expect(escalatedComplex.resolvedEffort).not.toBe("max");

    // When a model lacks xhigh, escalation caps cleanly at high
    const noXhigh = resolveAutoModelSelectionEffort({
      modelSelection: codexAuto,
      prompt:
        "Audit the security architecture and refactor the multi-file concurrency deadlock across the workspace.",
      previousTurnFailed: true,
      runtimeModel: {
        slug: "gpt-5.6-sol",
        name: "GPT-5.6 Sol",
        supportedReasoningEfforts: [{ value: "low" }, { value: "medium" }, { value: "high" }],
      },
    });
    expect(noXhigh.resolvedEffort).toBe("high");
  });

  it("defaults cleanly to medium on empty prompt at session start", () => {
    const res = resolveAutoModelSelectionEffort({
      modelSelection: {
        provider: "claudeAgent",
        model: "claude-sonnet-5",
        options: { effort: "auto" },
      },
    });
    expect(res.routed).toBe(true);
    expect(res.resolvedEffort).toBe("medium");
  });
});
