// Fixtures are sanitized from real captures: Claude Agent SDK replies to slash commands
// and Antigravity print-mode (`agy -p`) table output.
import { describe, expect, it } from "vitest";

import {
  classifyCommandOutput,
  formatPlainCommandOutput,
  parseConfigReport,
  parseContextReport,
  parseMcpSummary,
  parseModelReport,
  parseQuotaTable,
  parseTokenCount,
  parseUnavailableCommand,
  quotaTableToRateRows,
} from "./commandOutput";

const CONTEXT = `## Context Usage

**Model:** claude-model-a  
**Tokens:** 10.7k / 1m (1%)

### Estimated usage by category

| Category | Tokens | Percentage |
|----------|--------|------------|
| System prompt | 142 | 0.0% |
| System tools | 493 | 0.0% |
| System tools (deferred) | 13.1k | 1.3% |
| Custom agents | 142 | 0.0% |
| Skills | 10k | 1.0% |
| Messages | 10 | 0.0% |
| Free space | 956.3k | 95.6% |
| Autocompact buffer | 33k | 3.3% |

### Custom Agents

| Agent Type | Source | Tokens |
|------------|--------|--------|
| agent-a | User | 142 |

### Skills

| Skill | Source | Tokens |
|-------|--------|--------|
| skill-a | User | ~230 |
| skill-b | User | < 20 |`;

const MCP =
  "13 MCP server(s): 0 connected, 1 connecting, 8 not connected, 4 not configured, 0 disabled. Use `/mcp` in the terminal for details.";
const MODEL =
  "Current model: `Opus 5.5 (default)`\nUsage: /model <name>. Available: sonnet, opus, haiku, fable, best, sonnet[1m], opus[1m], fable[1m], opusplan, default, or a full model ID.";
const CONFIG = [
  "Usage: /config key=value [key=value ...]",
  "  autoCompact=true|false",
  "  editor=normal|vim",
  "  model=default|sonnet|opus",
].join("\n");
const AGENTS = `The /agents wizard has been removed.

Ask Claude to create or update subagents for you (e.g. "create a code-reviewer subagent that ..."),
or edit the files directly:
  • .claude/agents/       (this project)
  • ~/.claude/agents/     (all projects)

Docs: https://code.claude.com/docs/en/sub-agents`;
const AGY_USAGE =
  "Gemini Models\tWeekly Limit Remaining\t2%\t2026-12-08T06:26:25Z\nGemini Models\tFive Hour Limit Remaining\t98%\t2026-12-04T07:16:53Z\n";
const AGY_CONFIG =
  "agentMode\tauto\nallowNonWorkspaceAccess\tfalse\ncolorScheme\tdark\ncontextWindow\t\n";

describe("parseTokenCount", () => {
  it("reads the token labels /context prints", () => {
    expect(parseTokenCount("13.1k")).toBe(13_100);
    expect(parseTokenCount("1m")).toBe(1_000_000);
    expect(parseTokenCount("~230")).toBe(230);
    expect(parseTokenCount("< 20")).toBe(20);
    expect(parseTokenCount("n/a")).toBeNull();
  });
});

describe("parseContextReport", () => {
  it("parses Claude's /context markdown", () => {
    const report = parseContextReport(CONTEXT)!;
    expect(report).toMatchObject({
      model: "claude-model-a",
      usedTokens: 10_700,
      maxTokens: 1_000_000,
      usedLabel: "10.7k",
      maxLabel: "1m",
      usedPercent: 1,
    });
    expect(report.categories.map((category) => category.name)).toEqual([
      "System prompt",
      "System tools",
      "System tools (deferred)",
      "Custom agents",
      "Skills",
      "Messages",
    ]);
    expect(report.autocompactBuffer?.tokensLabel).toBe("33k");
    expect(report.freeSpace?.tokens).toBe(956_300);
    expect(report.details.map((table) => [table.title, table.rows.length])).toEqual([
      ["Custom Agents", 1],
      ["Skills", 2],
    ]);
  });

  it("returns null for other markdown", () => {
    expect(parseContextReport("## Summary\n\nAll good.")).toBeNull();
  });
});

describe("one-line and short replies", () => {
  it("parses Claude's /mcp summary", () => {
    expect(parseMcpSummary(MCP)).toEqual({
      total: 13,
      counts: [
        { count: 0, label: "connected" },
        { count: 1, label: "connecting" },
        { count: 8, label: "not connected" },
        { count: 4, label: "not configured" },
        { count: 0, label: "disabled" },
      ],
    });
  });

  it("parses Claude's /model reply", () => {
    expect(parseModelReport(MODEL)).toEqual({
      current: "Opus 5.5",
      isDefault: true,
      available: [
        "sonnet",
        "opus",
        "haiku",
        "fable",
        "best",
        "sonnet[1m]",
        "opus[1m]",
        "fable[1m]",
        "opusplan",
        "default",
      ],
    });
  });

  it("parses the unavailable notice", () => {
    expect(parseUnavailableCommand("/status isn't available in this environment.")).toBe("status");
    expect(parseUnavailableCommand("/release-notes isn’t available in this environment.")).toBe(
      "release-notes",
    );
    expect(parseUnavailableCommand("The /status command isn't available here.")).toBeNull();
  });
});

describe("parseConfigReport", () => {
  it("parses Claude's key=a|b list", () => {
    expect(parseConfigReport(CONFIG)).toEqual({
      kind: "options",
      usage: "Usage: /config key=value [key=value ...]",
      rows: [
        { key: "autoCompact", value: "true | false" },
        { key: "editor", value: "normal | vim" },
        { key: "model", value: "default | sonnet | opus" },
      ],
    });
  });

  it("parses Antigravity's tab-separated values", () => {
    expect(parseConfigReport(AGY_CONFIG)?.rows).toEqual([
      { key: "agentMode", value: "auto" },
      { key: "allowNonWorkspaceAccess", value: "false" },
      { key: "colorScheme", value: "dark" },
      { key: "contextWindow", value: "" },
    ]);
  });
});

describe("parseQuotaTable", () => {
  it("parses Antigravity's print-mode /usage table and names its windows", () => {
    const rows = parseQuotaTable(AGY_USAGE)!;
    expect(rows).toEqual([
      {
        group: "Gemini Models",
        name: "Weekly Limit Remaining",
        remainingPercent: 2,
        resetsAt: "2026-12-08T06:26:25Z",
      },
      {
        group: "Gemini Models",
        name: "Five Hour Limit Remaining",
        remainingPercent: 98,
        resetsAt: "2026-12-04T07:16:53Z",
      },
    ]);
    expect(quotaTableToRateRows(rows).map((row) => row.label)).toEqual(["Weekly", "5h"]);
    expect(
      quotaTableToRateRows([{ ...rows[0]!, group: "Claude Models", name: "Five Hour" }])[0]!.label,
    ).toBe("Claude 5h");
  });
});

describe("classifyCommandOutput", () => {
  it("picks the card for each real reply", () => {
    expect(classifyCommandOutput(CONTEXT)?.kind).toBe("context");
    expect(classifyCommandOutput(MCP)?.kind).toBe("mcpSummary");
    expect(classifyCommandOutput(MODEL)?.kind).toBe("model");
    expect(classifyCommandOutput(CONFIG)?.kind).toBe("config");
    expect(classifyCommandOutput(AGY_USAGE)?.kind).toBe("quotaTable");
    expect(classifyCommandOutput(AGY_CONFIG)?.kind).toBe("config");
    expect(classifyCommandOutput("/hooks isn't available in this environment.")?.kind).toBe(
      "unavailable",
    );
    expect(classifyCommandOutput(AGENTS)).toBeNull();
    expect(classifyCommandOutput("Sure, here is the fix.")).toBeNull();
  });
});

describe("formatPlainCommandOutput", () => {
  it("turns • lines into a list and keeps the rest", () => {
    expect(formatPlainCommandOutput(AGENTS)).toBe(
      [
        "The /agents wizard has been removed.",
        "",
        'Ask Claude to create or update subagents for you (e.g. "create a code-reviewer subagent that ..."),',
        "or edit the files directly:",
        "",
        "- .claude/agents/ (this project)",
        "- ~/.claude/agents/ (all projects)",
        "",
        "Docs: https://code.claude.com/docs/en/sub-agents",
      ].join("\n"),
    );
  });

  it("turns tab-separated runs into a table", () => {
    expect(formatPlainCommandOutput("Settings\nkey\tvalue\nother\ta|b")).toBe(
      ["Settings", "", "|  |  |", "| --- | --- |", "| key | value |", "| other | a\\|b |"].join(
        "\n",
      ),
    );
  });

  it("leaves text without bullets or tabs unchanged", () => {
    expect(formatPlainCommandOutput("line one\nline two")).toBe("line one\nline two");
  });
});
