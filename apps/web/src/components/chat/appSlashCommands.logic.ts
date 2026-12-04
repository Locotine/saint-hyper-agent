// FILE: appSlashCommands.logic.ts
// Purpose: Build the stored result for a slash command Saint answers in the app for
//          Antigravity threads. Over ACP, `agy` forwards /usage, /quota, /credits,
//          /context, /mcp, /model, /config and /help to the model as chat (burning quota
//          and guessing), so Saint answers them from data it already has instead.
// Layer: Pure chat logic (no React)

import type {
  ProviderContributions,
  ProviderGetMcpStatusResult,
  ProviderKind,
  ServerProviderUsageSnapshot,
} from "@saint/contracts";

import type {
  AppHandledSlashCommand,
  AppMcpServer,
  AppSlashCommandResult,
} from "~/lib/appSlashCommandResult";
import type { ContextWindowSnapshot } from "~/lib/contextWindow";
import {
  normalizeServerProviderUsageLines,
  normalizeServerProviderUsageRateLimit,
} from "~/lib/providerUsageSnapshot";
import { deriveVisibleRateLimitRows } from "~/lib/rateLimits";

/** Which providers Saint answers these commands for. Claude answers them itself. */
export function providerHandlesSlashCommandsInApp(provider: ProviderKind | null): boolean {
  return provider === "antigravity";
}

export const APP_SLASH_COMMAND_HELP: ReadonlyArray<{ name: string; description: string }> = [
  { name: "usage", description: "Quota rings, model-group limits and what used them" },
  { name: "quota", description: "Same as /usage" },
  { name: "credits", description: "Same as /usage, including any credits balance" },
  { name: "context", description: "How much of the context window this thread uses" },
  { name: "mcp", description: "MCP servers Saint passed into this session" },
  { name: "model", description: "Current model and effort, with a button to change it" },
  { name: "config", description: "Saint settings for this thread" },
  { name: "help", description: "This list" },
];

const USAGE_COMMANDS: ReadonlySet<AppHandledSlashCommand> = new Set(["usage", "quota", "credits"]);

export function commandNeedsUsage(command: AppHandledSlashCommand): boolean {
  return USAGE_COMMANDS.has(command);
}

export interface BuildAppSlashCommandResultInput {
  readonly command: AppHandledSlashCommand;
  readonly args: string;
  readonly provider: ProviderKind;
  readonly capturedAt: string;
  readonly usageSnapshot?: ServerProviderUsageSnapshot | null;
  readonly contributions?: ProviderContributions | null;
  readonly mcpStatus?: ProviderGetMcpStatusResult | null;
  readonly contextWindow: ContextWindowSnapshot | null;
  readonly model: string | null;
  readonly effort: string | null;
  readonly configRows: ReadonlyArray<{ readonly key: string; readonly value: string }>;
}

function contextOf(input: BuildAppSlashCommandResultInput) {
  const window = input.contextWindow;
  return {
    usedTokens: window?.usedTokens ?? null,
    maxTokens: window?.maxTokens ?? null,
    usedPercent: window?.usedPercentage ?? null,
    model: input.model,
  };
}

/** The RPC's servers in the stored shape (the fields already line up). */
export function mcpServersOf(
  status: ProviderGetMcpStatusResult | null | undefined,
): ReadonlyArray<AppMcpServer> {
  return status?.servers ?? [];
}

export function buildAppSlashCommandResult(
  input: BuildAppSlashCommandResultInput,
): AppSlashCommandResult {
  const base = {
    command: input.command,
    args: input.args,
    provider: input.provider,
    capturedAt: input.capturedAt,
  };
  switch (input.command) {
    case "usage":
    case "quota":
    case "credits": {
      const snapshot = input.usageSnapshot ?? null;
      const rateLimit = normalizeServerProviderUsageRateLimit(snapshot);
      return {
        ...base,
        usage: {
          planName: snapshot?.planName ?? null,
          rows: rateLimit ? deriveVisibleRateLimitRows([rateLimit]) : [],
          usageLines: normalizeServerProviderUsageLines(snapshot).map(({ label, value }) => ({
            label,
            value,
          })),
          notice: snapshot?.status && snapshot.status !== "ok" ? (snapshot.detail ?? null) : null,
          contributions: input.contributions
            ? input.contributions.windows.map((window) => ({
                window: window.window,
                turnCount: window.turnCount,
                sessionCount: window.sessionCount,
                longSessionPercent: window.longSessionPercent,
                highContextPercent: window.highContextPercent,
                peakConcurrentSessions: window.peakConcurrentSessions,
                topProjects: window.topProjects.map(({ name, percent }) => ({ name, percent })),
                topModels: window.topModels.map(({ name, percent }) => ({ name, percent })),
              }))
            : null,
        },
        context: contextOf(input),
      };
    }
    case "context":
      return {
        ...base,
        context: contextOf(input),
        model: { model: input.model, effort: input.effort },
      };
    case "mcp":
      return {
        ...base,
        mcp: { live: input.mcpStatus?.live === true, servers: mcpServersOf(input.mcpStatus) },
      };
    case "model":
      return { ...base, model: { model: input.model, effort: input.effort } };
    case "config":
      return { ...base, config: { rows: input.configRows } };
    case "help":
      return { ...base, help: { commands: APP_SLASH_COMMAND_HELP } };
  }
}
