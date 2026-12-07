import { describe, expect, it } from "vitest";

import { parseClaudeUsageReport } from "~/lib/claudeUsageReport";
import { deriveProviderUsageDisplayRow } from "~/lib/providerUsageDisplay";

import { deriveUsageGroupRows, deriveUsageReportRings } from "./usageRings.logic";

const REPORT = parseClaudeUsageReport(
  [
    "Current session: 12% used · resets 4pm (Asia/Ho_Chi_Minh)",
    "Current week (all models): 34% used · resets Dec 9, 4:59am (Asia/Ho_Chi_Minh)",
    "Current week (Fable): 0% used · resets Dec 9, 4:59am (Asia/Ho_Chi_Minh)",
  ].join("\n"),
)!;

const CONTEXT = { usedTokens: 156_000, maxTokens: 200_000, usedPercent: 78 };

function liveRow(label: string, remainingPercent: number) {
  return deriveProviderUsageDisplayRow({ id: `row-${label}`, label, remainingPercent });
}

function summary(rings: ReturnType<typeof deriveUsageReportRings>["primary"]) {
  return rings.map(({ label, usedPercent, source }) => ({ label, usedPercent, source }));
}

describe("deriveUsageReportRings", () => {
  it("prefers live Claude account windows and the thread context window", () => {
    const rings = deriveUsageReportRings({
      provider: "claudeAgent",
      report: REPORT,
      liveRows: [liveRow("5h", 60), liveRow("Weekly", 70)],
      context: CONTEXT,
    });
    expect(summary(rings.primary)).toEqual([
      { label: "Context", usedPercent: 78, source: "live" },
      { label: "5h", usedPercent: 40, source: "live" },
      { label: "Weekly", usedPercent: 30, source: "live" },
    ]);
    expect(rings.primary[0]!.detail).toBe("156k / 200k");
    expect(rings.primary[0]!.tone).toBe("low");
  });

  it("falls back to Claude's printed numbers, and to an empty ring without either", () => {
    const rings = deriveUsageReportRings({
      provider: "claudeAgent",
      report: REPORT,
      liveRows: [],
      context: null,
    });
    expect(
      rings.primary.map(({ label, usedPercent, detail, source }) => ({
        label,
        usedPercent,
        detail,
        source,
      })),
    ).toEqual([
      { label: "Context", usedPercent: null, detail: null, source: "none" },
      { label: "5h", usedPercent: 12, detail: "Resets 4pm", source: "report" },
      { label: "Weekly", usedPercent: 34, detail: "Resets Dec 9, 4:59am", source: "report" },
    ]);
    expect(rings.extra.map(({ label, usedPercent }) => ({ label, usedPercent }))).toEqual([
      { label: "Fable", usedPercent: 0 },
    ]);
  });

  it("reads Antigravity's primary Gemini pool, not a named pool, for 5h and Weekly", () => {
    const rings = deriveUsageReportRings({
      provider: "antigravity",
      report: null,
      liveRows: [
        liveRow("Claude 5h", 10),
        liveRow("5h", 98),
        liveRow("Claude Weekly", 5),
        liveRow("Weekly", 2),
      ],
      context: { usedTokens: 25_930, maxTokens: 1_048_576, usedPercent: 2.47 },
    });
    expect(summary(rings.primary)).toEqual([
      { label: "Context", usedPercent: 2.5, source: "live" },
      { label: "5h", usedPercent: 2, source: "live" },
      { label: "Weekly", usedPercent: 98, source: "live" },
    ]);
    expect(rings.primary[2]!.tone).toBe("critical");
  });

  it("leaves Antigravity's 5h and Weekly empty without the Gemini pool, ignoring named pools", () => {
    const rings = deriveUsageReportRings({
      provider: "antigravity",
      report: null,
      liveRows: [liveRow("Claude Weekly", 40), liveRow("Other Weekly", 25)],
      context: null,
    });
    expect(rings.primary[2]).toMatchObject({ label: "Weekly", usedPercent: null, source: "none" });
    expect(rings.primary[1]).toMatchObject({ label: "5h", usedPercent: null, source: "none" });
  });

  it("never uses a Claude report's numbers for another provider", () => {
    const rings = deriveUsageReportRings({
      provider: "antigravity",
      report: REPORT,
      liveRows: [],
      context: null,
    });
    expect(rings.primary.map((ring) => ring.source)).toEqual(["none", "none", "none"]);
    expect(rings.extra).toEqual([]);
  });
});

describe("deriveUsageGroupRows", () => {
  it("names Antigravity's pools by model group", () => {
    expect(
      deriveUsageGroupRows("antigravity", [liveRow("5h", 98), liveRow("Claude Weekly", 40)]).map(
        ({ label, usedPercent }) => ({ label, usedPercent }),
      ),
    ).toEqual([
      { label: "Gemini models · 5h", usedPercent: 2 },
      { label: "Claude models · Weekly", usedPercent: 60 },
    ]);
    expect(deriveUsageGroupRows("claudeAgent", [liveRow("5h", 98)])).toEqual([]);
  });
});
