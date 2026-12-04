import { describe, expect, it } from "vitest";

import { parseClaudeUsageReport } from "./claudeUsageReport";

const NEWLINE_SAMPLE = `You are currently using your subscription to power your Claude Code usage

Current week (all models): 34% used · resets Dec 9, 4:59am (Asia/Ho_Chi_Minh)
Current week (Fable): 0% used · resets Dec 9, 4:59am (Asia/Ho_Chi_Minh)

What's contributing to your usage? Approximate · sessions on this machine only · shares overlap

Last 24h · 4040 requests · 33 sessions
69% Start fresh when you switch tasks · run /clear
13% Run fewer sessions at once · up to 5 at once
12% Turn off skills you don't use · 17k tokens per request
11% Check which model "general-purpose" subagents use
Top skills: /hydra-groom 2%, /hydra-implement 2%, /hydra-browse 2%, /qc-retest 2%, /env-contract 1%
Top subagents: general-purpose 11%, hydra-reviewer 10%, hydra-implement 7%, hydra-user-1 3%, review 1%, worker-high 1%
Top MCP servers: pw-slot-1 3%

Last 7d · 9651 requests · 64 sessions
85% Check which models your subagents use · share covers whole sessions, not only subagents
70% Start fresh when you switch tasks · run /clear
25% Review sessions active over many hours · whole sessions with requests in 8 or more separate hours
13% See what fills your context · run /context
10% Run fewer sessions at once · up to 6 at once
Top skills: /spec-bug 1%, /qc-retest 1%, ..., +2 more
Top subagents: general-purpose 7%, worker-high 4%, ..., +5 more
Top MCP servers: pw-slot-1 1%, browser 1%`;

// The same report after markdown-style collapsing: single newlines became spaces.
const COLLAPSED_SAMPLE = NEWLINE_SAMPLE.split("\n\n")
  .map((paragraph) => paragraph.replace(/\n/g, " "))
  .join(" ");

function expectFullReport(text: string) {
  const report = parseClaudeUsageReport(text);
  expect(report).not.toBeNull();
  expect(report!.planLabel).toBe("Subscription");
  expect(report!.timezone).toBe("Asia/Ho_Chi_Minh");
  expect(report!.limits).toEqual([
    {
      label: "Current week (all models)",
      shortLabel: "Weekly",
      kind: "weekAll",
      usedPercent: 34,
      resetText: "Dec 9, 4:59am",
    },
    {
      label: "Current week (Fable)",
      shortLabel: "Fable",
      kind: "other",
      usedPercent: 0,
      resetText: "Dec 9, 4:59am",
    },
  ]);
  expect(report!.contributionsTitle).toBe("What's contributing to your usage?");
  expect(report!.contributionsNote).toBe(
    "Approximate · sessions on this machine only · shares overlap",
  );
  expect(report!.windows.map((window) => window.label)).toEqual(["Last 24h", "Last 7d"]);

  const [day, week] = report!.windows;
  expect(day!.requests).toBe(4040);
  expect(day!.sessions).toBe(33);
  expect(day!.tips).toEqual([
    { percent: 69, text: "Start fresh when you switch tasks · run /clear" },
    { percent: 13, text: "Run fewer sessions at once · up to 5 at once" },
    { percent: 12, text: "Turn off skills you don't use · 17k tokens per request" },
    { percent: 11, text: 'Check which model "general-purpose" subagents use' },
  ]);
  expect(day!.topSkills?.items).toHaveLength(5);
  expect(day!.topSkills?.items[0]).toEqual({ name: "/hydra-groom", percent: 2 });
  expect(day!.topSubagents?.items.map((item) => item.name)).toEqual([
    "general-purpose",
    "hydra-reviewer",
    "hydra-implement",
    "hydra-user-1",
    "review",
    "worker-high",
  ]);
  expect(day!.topMcpServers).toEqual({
    items: [{ name: "pw-slot-1", percent: 3 }],
    moreCount: null,
  });

  expect(week!.requests).toBe(9651);
  expect(week!.sessions).toBe(64);
  expect(week!.tips.map((tip) => tip.percent)).toEqual([85, 70, 25, 13, 10]);
  expect(week!.topSkills).toEqual({
    items: [
      { name: "/spec-bug", percent: 1 },
      { name: "/qc-retest", percent: 1 },
    ],
    moreCount: 2,
  });
  expect(week!.topSubagents?.moreCount).toBe(5);
  expect(week!.topMcpServers?.items).toEqual([
    { name: "pw-slot-1", percent: 1 },
    { name: "browser", percent: 1 },
  ]);
  expect(report!.extraLines).toEqual([]);
}

// Sanitized from a real Claude Agent SDK `/usage` (and `/cost`) reply: indented tips that
// start lowercase, the "limits usage" heading, and the qualifier on its own line.
const SDK_SAMPLE = `You are currently using your subscription to power your Claude Code usage

Current session: 68% used · resets Dec 4, 2:09pm (Asia/Ho_Chi_Minh)
Current week (all models): 66% used · resets Dec 7, 11:59am (Asia/Ho_Chi_Minh)

What's contributing to your limits usage?
Approximate, based on local sessions on this machine — does not include other devices or claude.ai. Behaviors are independent characteristics, not a breakdown.

Last 24h · 783 requests · 6 sessions
  95% of your usage came from subagent-heavy sessions
  60% of your usage was at >150k context
  Top skills: /verify 10%
  Top subagents: worker-a 22%, Explore 11%
  Top MCP servers: server-a 1%

Last 7d · 1514 requests · 24 sessions
  74% of your usage came from subagent-heavy sessions
  65% of your usage was at >150k context
  Top skills: /skill-a 6%, /verify 5%
  Top subagents: worker-a 14%, Explore 5%, agent-b 2%
  Top MCP servers: server-a 2%`;

function expectSdkReport(text: string) {
  const report = parseClaudeUsageReport(text);
  expect(report).not.toBeNull();
  expect(report!.limits.map((limit) => [limit.kind, limit.usedPercent, limit.resetText])).toEqual([
    ["session", 68, "Dec 4, 2:09pm"],
    ["weekAll", 66, "Dec 7, 11:59am"],
  ]);
  expect(report!.contributionsTitle).toBe("What's contributing to your limits usage?");
  expect(report!.contributionsNote).toMatch(/^Approximate, based on local sessions/);
  const [day, week] = report!.windows;
  expect(day).toMatchObject({ label: "Last 24h", requests: 783, sessions: 6 });
  expect(day!.tips).toEqual([
    { percent: 95, text: "of your usage came from subagent-heavy sessions" },
    { percent: 60, text: "of your usage was at >150k context" },
  ]);
  expect(day!.topSubagents?.items).toEqual([
    { name: "worker-a", percent: 22 },
    { name: "Explore", percent: 11 },
  ]);
  expect(week).toMatchObject({ label: "Last 7d", requests: 1514, sessions: 24 });
  expect(week!.topSkills?.items.map((item) => item.name)).toEqual(["/skill-a", "/verify"]);
  expect(report!.extraLines).toEqual([]);
}

describe("parseClaudeUsageReport", () => {
  it("parses the SDK report with indented lowercase tips", () => {
    expectSdkReport(SDK_SAMPLE);
  });

  it("parses the SDK report when collapsed into one paragraph", () => {
    expectSdkReport(SDK_SAMPLE.replace(/\s*\n\s*/g, " "));
  });

  it("parses the newline-separated report", () => {
    expectFullReport(NEWLINE_SAMPLE);
  });

  it("parses the report when its lines arrive collapsed into one paragraph", () => {
    expect(COLLAPSED_SAMPLE).not.toContain("\n");
    expectFullReport(COLLAPSED_SAMPLE);
  });

  it("parses a Current session line as the 5h limit", () => {
    const report = parseClaudeUsageReport(
      [
        "Current session: 12% used · resets 4pm (Asia/Ho_Chi_Minh)",
        "Current week (all models): 34% used · resets Dec 9, 4:59am (Asia/Ho_Chi_Minh)",
      ].join("\n"),
    );
    expect(report?.limits).toEqual([
      {
        label: "Current session",
        shortLabel: "5h",
        kind: "session",
        usedPercent: 12,
        resetText: "4pm",
      },
      {
        label: "Current week (all models)",
        shortLabel: "Weekly",
        kind: "weekAll",
        usedPercent: 34,
        resetText: "Dec 9, 4:59am",
      },
    ]);
    expect(report?.windows).toEqual([]);
  });

  it("parses the bar layout with the percent and reset on their own lines", () => {
    const report = parseClaudeUsageReport(
      [
        "Current session",
        "█████                                              10% used",
        "Resets 5pm (Asia/Ho_Chi_Minh)",
        "",
        "Current week (Sonnet only)",
        "█                                                  2% used",
        "Resets Dec 9, 4:59am (Asia/Ho_Chi_Minh)",
      ].join("\n"),
    );
    expect(report?.limits).toEqual([
      {
        label: "Current session",
        shortLabel: "5h",
        kind: "session",
        usedPercent: 10,
        resetText: "5pm",
      },
      {
        label: "Current week (Sonnet only)",
        shortLabel: "Sonnet",
        kind: "other",
        usedPercent: 2,
        resetText: "Dec 9, 4:59am",
      },
    ]);
  });

  it("keeps unrecognized lines inside a report", () => {
    const report = parseClaudeUsageReport(
      `${NEWLINE_SAMPLE}\n\nExtra usage is turned off for this account`,
    );
    expect(report?.extraLines).toEqual(["Extra usage is turned off for this account"]);
  });

  it("returns null for text that is not a usage report", () => {
    expect(parseClaudeUsageReport("Here is the fix for the failing test.")).toBeNull();
    expect(
      parseClaudeUsageReport(
        "The current week (all models) limit is shared by every model you use, so watch it.",
      ),
    ).toBeNull();
    expect(
      parseClaudeUsageReport(
        "## Usage\n\n- Current week (all models): 34% used\n- Current session: 5% used",
      ),
    ).toBeNull();
  });
});
