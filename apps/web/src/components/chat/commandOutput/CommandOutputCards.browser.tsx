// FILE: CommandOutputCards.browser.tsx
// Purpose: Browser coverage for the transcript's command-output cards: Claude replies
//          (/usage, /context, /model, /config, unavailable notices) and the results Saint
//          stores for Antigravity commands it answers in the app.

import "../../../index.css";

import type { ServerProviderUsageSnapshot } from "@saint/contracts";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import type { ReactNode } from "react";
import { page } from "vitest/browser";
import { describe, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

const appSettingsMocks = vi.hoisted(() => ({
  useAppSettings: vi.fn(() => ({ settings: { codexHomePath: "" } })),
}));

vi.mock("~/appSettings", () => ({
  useAppSettings: appSettingsMocks.useAppSettings,
}));

import { decodeAppSlashCommandResult } from "~/lib/appSlashCommandResult";
import { classifyCommandOutput } from "~/lib/commandOutput";
import type { ContextWindowSnapshot } from "~/lib/contextWindow";
import { serverQueryKeys } from "~/lib/serverReactQuery";

import { AppSlashCommandResultCard, CommandOutputCard } from "./CommandOutputCard";
import { CommandOutputContext, type CommandOutputContextValue } from "./commandOutputContext";

const CLAUDE_USAGE = [
  "You are currently using your subscription to power your Claude Code usage",
  "",
  "Current session: 68% used · resets Dec 4, 2:09pm (Asia/Ho_Chi_Minh)",
  "Current week (all models): 66% used · resets Dec 7, 11:59am (Asia/Ho_Chi_Minh)",
  "",
  "What's contributing to your limits usage?",
  "Approximate, based on local sessions on this machine.",
  "",
  "Last 24h · 783 requests · 6 sessions",
  "  95% of your usage came from subagent-heavy sessions",
  "  Top skills: /verify 10%",
  "  Top subagents: worker-a 22%, Explore 11%",
  "",
  "Last 7d · 1514 requests · 24 sessions",
  "  74% of your usage came from subagent-heavy sessions",
  "  Top skills: /skill-a 6%, ..., +2 more",
].join("\n");

const CLAUDE_CONTEXT = [
  "## Context Usage",
  "",
  "**Model:** claude-model-a  ",
  "**Tokens:** 10.7k / 1m (1%)",
  "",
  "### Estimated usage by category",
  "",
  "| Category | Tokens | Percentage |",
  "|----------|--------|------------|",
  "| System tools (deferred) | 13.1k | 1.3% |",
  "| Skills | 10k | 1.0% |",
  "| Free space | 956.3k | 95.6% |",
  "| Autocompact buffer | 33k | 3.3% |",
  "",
  "### Skills",
  "",
  "| Skill | Source | Tokens |",
  "|-------|--------|--------|",
  "| skill-a | User | ~230 |",
  "| skill-b | User | < 20 |",
].join("\n");

function claudeSnapshot(): ServerProviderUsageSnapshot {
  return {
    provider: "claudeAgent",
    instanceId: "claudeAgent",
    updatedAt: "2026-12-04T12:00:00.000Z",
    limits: [{ window: "5h", usedPercent: 40, windowDurationMins: 300 }],
    usageLines: [],
    source: "test",
    status: "ok",
  } as ServerProviderUsageSnapshot;
}

function ThreadProvider(props: { value: CommandOutputContextValue; children: ReactNode }) {
  return (
    <CommandOutputContext.Provider value={props.value}>
      {props.children}
    </CommandOutputContext.Provider>
  );
}

function renderWithThread(node: ReactNode, thread: Partial<CommandOutputContextValue> = {}) {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false, enabled: false } },
  });
  queryClient.setQueryData(serverQueryKeys.allProviderUsage(), [claudeSnapshot()]);
  const value: CommandOutputContextValue = {
    threadId: null,
    isServerThread: false,
    contextWindow: {
      usedTokens: 10_700,
      maxTokens: 1_000_000,
      usedPercentage: 1,
    } as unknown as ContextWindowSnapshot,
    provider: "claudeAgent",
    providerInstanceId: undefined,
    ...thread,
  };
  return render(
    <QueryClientProvider client={queryClient}>
      <ThreadProvider value={value}>
        <div style={{ width: 720 }}>{node}</div>
      </ThreadProvider>
    </QueryClientProvider>,
  );
}

describe("command output cards", () => {
  it("renders Claude's /usage with live and printed rings, window tabs and the original text", async () => {
    await renderWithThread(
      <CommandOutputCard output={classifyCommandOutput(CLAUDE_USAGE)!} rawText={CLAUDE_USAGE} />,
    );
    await expect.element(page.getByText("Claude usage", { exact: true })).toBeVisible();
    await expect.element(page.getByRole("group", { name: /^Context: 1% used/ })).toBeVisible();
    // 5h comes from live account usage; Weekly falls back to the printed number.
    await expect.element(page.getByRole("group", { name: /^5h: 40% used/ })).toBeVisible();
    await expect
      .element(page.getByRole("group", { name: "Weekly: 66% used, Resets Dec 7, 11:59am" }))
      .toBeVisible();
    await expect
      .element(page.getByText("of your usage came from subagent-heavy sessions").first())
      .toBeVisible();
    await page.getByRole("radio", { name: /^Last 7d/ }).click();
    await expect.element(page.getByText("+2 more", { exact: true })).toBeVisible();
    await page.getByRole("button", { name: "Show original text" }).click();
    await expect
      .element(page.getByRole("button", { name: "Hide original text" }))
      .toHaveAttribute("aria-expanded", "true");
  });

  it("renders Claude's /context with category bars and folded detail tables", async () => {
    await renderWithThread(
      <CommandOutputCard
        output={classifyCommandOutput(CLAUDE_CONTEXT)!}
        rawText={CLAUDE_CONTEXT}
      />,
    );
    await expect.element(page.getByText("10.7k / 1m", { exact: true })).toBeVisible();
    await expect.element(page.getByText("1% used · auto-compact keeps 33k")).toBeVisible();
    await expect.element(page.getByText("System tools (deferred)").first()).toBeVisible();
    await expect.element(page.getByRole("progressbar", { name: "Skills" })).toBeInTheDocument();
    expect(page.getByRole("progressbar", { name: "Free space" }).query()).toBeNull();
    const skills = page.getByRole("button", { name: "Skills · 2" });
    await skills.click();
    await expect.element(page.getByText("skill-a", { exact: true })).toBeVisible();
  });

  it("offers Saint's model picker and Status dialog for /model and unavailable commands", async () => {
    const onOpenModelPicker = vi.fn();
    const onOpenStatus = vi.fn();
    const model =
      "Current model: `Opus 5.5 (default)`\nUsage: /model <name>. Available: sonnet, opus, haiku, or a full model ID.";
    await renderWithThread(
      <>
        <CommandOutputCard output={classifyCommandOutput(model)!} rawText={model} />
        <CommandOutputCard
          output={classifyCommandOutput("/status isn't available in this environment.")!}
          rawText="/status isn't available in this environment."
        />
      </>,
      { onOpenModelPicker, onOpenStatus },
    );
    await expect.element(page.getByText("Opus 5.5", { exact: true })).toBeVisible();
    await page.getByRole("button", { name: "Change model" }).click();
    expect(onOpenModelPicker).toHaveBeenCalledTimes(1);
    await page.getByRole("button", { name: "Open Saint Status" }).click();
    expect(onOpenStatus).toHaveBeenCalledTimes(1);
  });

  it("folds /config after five rows", async () => {
    const config = [
      "Usage: /config key=value [key=value ...]",
      ...Array.from({ length: 8 }, (_, index) => `  setting${index}=true|false`),
    ].join("\n");
    await renderWithThread(
      <CommandOutputCard output={classifyCommandOutput(config)!} rawText={config} />,
    );
    await expect.element(page.getByText("setting4", { exact: true })).toBeVisible();
    await expect
      .element(page.getByRole("button", { name: "3 more" }))
      .toHaveAttribute("aria-expanded", "false");
  });

  it("renders a stored Antigravity /usage result with Saint-computed contributions", async () => {
    const result = decodeAppSlashCommandResult({
      command: "usage",
      args: "",
      provider: "antigravity",
      capturedAt: "2026-12-04T05:00:00.000Z",
      usage: {
        planName: "Cloud Code quota",
        rows: [
          { id: "a", label: "5h", remainingPercent: 98 },
          { id: "b", label: "Weekly", remainingPercent: 2 },
        ],
        usageLines: [{ label: "Credits", value: "0" }],
        notice: null,
        contributions: [
          {
            window: "24h",
            turnCount: 12,
            sessionCount: 3,
            longSessionPercent: 40,
            highContextPercent: 0,
            peakConcurrentSessions: 2,
            topProjects: [{ name: "project-a", percent: 75 }],
            topModels: [{ name: "Model A", percent: 100 }],
          },
          {
            window: "7d",
            turnCount: 0,
            sessionCount: 0,
            longSessionPercent: 0,
            highContextPercent: 0,
            peakConcurrentSessions: 0,
            topProjects: [],
            topModels: [],
          },
        ],
      },
      context: { usedTokens: 25_930, maxTokens: 1_048_576, usedPercent: 2.47, model: "Model A" },
    })!;
    await renderWithThread(<AppSlashCommandResultCard result={result} />, {
      provider: "antigravity",
    });
    await expect.element(page.getByText("Antigravity usage", { exact: true })).toBeVisible();
    await expect.element(page.getByRole("group", { name: /^Weekly: 98% used/ })).toBeVisible();
    await expect.element(page.getByRole("group", { name: /^Context: 2.5% used/ })).toBeVisible();
    await expect.element(page.getByText("Gemini models · Weekly")).toBeVisible();
    await expect.element(page.getByText("Saint-computed", { exact: true })).toBeVisible();
    await expect.element(page.getByText("project-a", { exact: true })).toBeVisible();
    await expect.element(page.getByText(/Saint handled/)).toBeVisible();
  });

  it("renders a stored Antigravity /mcp result from the servers Saint passed in", async () => {
    const result = decodeAppSlashCommandResult({
      command: "mcp",
      args: "",
      provider: "antigravity",
      capturedAt: "2026-12-04T05:00:00.000Z",
      mcp: {
        live: true,
        servers: [{ name: "saint", status: "configured", transport: "http", scope: "saint" }],
      },
    })!;
    await renderWithThread(<AppSlashCommandResultCard result={result} />, {
      provider: "antigravity",
    });
    await expect.element(page.getByText("saint", { exact: true })).toBeVisible();
    await expect.element(page.getByText("passed to session")).toBeVisible();
  });
});
