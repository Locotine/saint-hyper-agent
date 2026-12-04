// FILE: appSlashCommandResult.ts
// Purpose: The persisted result of a slash command Saint handles in the app instead of
//          sending it to the model (Antigravity's /usage, /quota, /credits, /context, /mcp,
//          /model, /config, /help). It is stored as a thread activity so the card survives
//          reload; this module owns the activity kind, the payload shape and its decoder.
// Layer: Pure web logic (no React)
// Notes: The payload is a snapshot taken when the command ran, so a reloaded card shows
//        what the user saw then. Decoding is defensive: activities are untrusted JSON.

import type { ProviderKind } from "@saint/contracts";
import {
  matchAntigravitySaintHandledSlashCommand,
  type AntigravitySaintHandledSlashCommand,
} from "@saint/shared/antigravitySlashCommands";

import type { OpenUsageUsageLine } from "./openUsageRateLimits";
import type { VisibleRateLimitRow } from "./rateLimits";

export const APP_SLASH_COMMAND_RESULT_ACTIVITY_KIND = "saint.slash-command.result";

export type AppHandledSlashCommand = AntigravitySaintHandledSlashCommand;

export interface AppContributionShare {
  readonly name: string;
  readonly percent: number;
}

export interface AppContributionWindow {
  readonly window: "24h" | "7d";
  readonly turnCount: number;
  readonly sessionCount: number;
  readonly longSessionPercent: number;
  readonly highContextPercent: number;
  readonly peakConcurrentSessions: number;
  readonly topProjects: ReadonlyArray<AppContributionShare>;
  readonly topModels: ReadonlyArray<AppContributionShare>;
}

export interface AppMcpServer {
  readonly name: string;
  readonly status: string;
  readonly toolCount?: number | undefined;
  readonly transport?: string | undefined;
  readonly scope?: string | undefined;
  readonly error?: string | undefined;
}

export interface AppSlashCommandResult {
  readonly command: AppHandledSlashCommand;
  readonly args: string;
  readonly provider: ProviderKind;
  readonly capturedAt: string;
  readonly usage?: {
    readonly planName: string | null;
    readonly rows: ReadonlyArray<VisibleRateLimitRow>;
    readonly usageLines: ReadonlyArray<OpenUsageUsageLine>;
    readonly notice: string | null;
    /** Saint-computed from its own threads on this machine; null when unavailable. */
    readonly contributions: ReadonlyArray<AppContributionWindow> | null;
  };
  readonly context?: {
    readonly usedTokens: number | null;
    readonly maxTokens: number | null;
    readonly usedPercent: number | null;
    readonly model: string | null;
  };
  readonly mcp?: {
    readonly live: boolean;
    readonly servers: ReadonlyArray<AppMcpServer>;
  };
  readonly model?: {
    readonly model: string | null;
    readonly effort: string | null;
  };
  readonly config?: {
    readonly rows: ReadonlyArray<{ readonly key: string; readonly value: string }>;
  };
  readonly help?: {
    readonly commands: ReadonlyArray<{ readonly name: string; readonly description: string }>;
  };
}

/** `/usage`, `/MCP list`, … → command + args; null for anything else. */
export function parseAppHandledSlashCommand(
  prompt: string,
): { readonly command: AppHandledSlashCommand; readonly args: string } | null {
  const trimmed = prompt.trim();
  const command = matchAntigravitySaintHandledSlashCommand(trimmed);
  if (!command) return null;
  return { command, args: trimmed.slice(command.length + 1).trim() };
}

function asRecord(value: unknown): Record<string, unknown> | null {
  return value !== null && typeof value === "object" && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : null;
}

function asArray(value: unknown): ReadonlyArray<unknown> {
  return Array.isArray(value) ? value : [];
}

function asString(value: unknown): string | null {
  return typeof value === "string" && value.trim().length > 0 ? value : null;
}

function asNumber(value: unknown): number | null {
  return typeof value === "number" && Number.isFinite(value) ? value : null;
}

function decodeShares(value: unknown): AppContributionShare[] {
  return asArray(value).flatMap((entry) => {
    const record = asRecord(entry);
    const name = asString(record?.name);
    const percent = asNumber(record?.percent);
    return name && percent !== null ? [{ name, percent }] : [];
  });
}

function decodeContributions(value: unknown): AppContributionWindow[] | null {
  if (!Array.isArray(value)) return null;
  return value.flatMap((entry) => {
    const record = asRecord(entry);
    const window = record?.window;
    if (window !== "24h" && window !== "7d") return [];
    return [
      {
        window,
        turnCount: asNumber(record?.turnCount) ?? 0,
        sessionCount: asNumber(record?.sessionCount) ?? 0,
        longSessionPercent: asNumber(record?.longSessionPercent) ?? 0,
        highContextPercent: asNumber(record?.highContextPercent) ?? 0,
        peakConcurrentSessions: asNumber(record?.peakConcurrentSessions) ?? 0,
        topProjects: decodeShares(record?.topProjects),
        topModels: decodeShares(record?.topModels),
      },
    ];
  });
}

function decodeRateRows(value: unknown): VisibleRateLimitRow[] {
  return asArray(value).flatMap((entry) => {
    const record = asRecord(entry);
    const id = asString(record?.id);
    const label = asString(record?.label);
    const remainingPercent = asNumber(record?.remainingPercent);
    if (!id || !label || remainingPercent === null) return [];
    const resetsAt = asString(record?.resetsAt);
    const windowDurationMins = asNumber(record?.windowDurationMins);
    return [
      {
        id,
        label,
        remainingPercent,
        ...(resetsAt ? { resetsAt } : {}),
        ...(windowDurationMins !== null ? { windowDurationMins } : {}),
      },
    ];
  });
}

/** The stored result, or null when the payload is not one (unknown or damaged). */
export function decodeAppSlashCommandResult(payload: unknown): AppSlashCommandResult | null {
  const record = asRecord(payload);
  const parsed = parseAppHandledSlashCommand(`/${asString(record?.command) ?? ""}`);
  const provider = asString(record?.provider);
  const capturedAt = asString(record?.capturedAt);
  if (!record || !parsed || !provider || !capturedAt) return null;

  const usage = asRecord(record.usage);
  const context = asRecord(record.context);
  const mcp = asRecord(record.mcp);
  const model = asRecord(record.model);
  const config = asRecord(record.config);
  const help = asRecord(record.help);
  return {
    command: parsed.command,
    args: asString(record.args) ?? "",
    provider: provider as ProviderKind,
    capturedAt,
    ...(usage
      ? {
          usage: {
            planName: asString(usage.planName),
            rows: decodeRateRows(usage.rows),
            usageLines: asArray(usage.usageLines).flatMap((entry) => {
              const line = asRecord(entry);
              const label = asString(line?.label);
              const value = asString(line?.value);
              return label && value ? [{ label, value }] : [];
            }),
            notice: asString(usage.notice),
            contributions: decodeContributions(usage.contributions),
          },
        }
      : {}),
    ...(context
      ? {
          context: {
            usedTokens: asNumber(context.usedTokens),
            maxTokens: asNumber(context.maxTokens),
            usedPercent: asNumber(context.usedPercent),
            model: asString(context.model),
          },
        }
      : {}),
    ...(mcp
      ? {
          mcp: {
            live: mcp.live === true,
            servers: asArray(mcp.servers).flatMap((entry) => {
              const server = asRecord(entry);
              const name = asString(server?.name);
              const status = asString(server?.status);
              if (!name || !status) return [];
              const toolCount = asNumber(server?.toolCount);
              const transport = asString(server?.transport);
              const scope = asString(server?.scope);
              const error = asString(server?.error);
              return [
                {
                  name,
                  status,
                  ...(toolCount !== null ? { toolCount } : {}),
                  ...(transport ? { transport } : {}),
                  ...(scope ? { scope } : {}),
                  ...(error ? { error } : {}),
                },
              ];
            }),
          },
        }
      : {}),
    ...(model ? { model: { model: asString(model.model), effort: asString(model.effort) } } : {}),
    ...(config
      ? {
          config: {
            rows: asArray(config.rows).flatMap((entry) => {
              const row = asRecord(entry);
              const key = asString(row?.key);
              return key ? [{ key, value: typeof row?.value === "string" ? row.value : "" }] : [];
            }),
          },
        }
      : {}),
    ...(help
      ? {
          help: {
            commands: asArray(help.commands).flatMap((entry) => {
              const command = asRecord(entry);
              const name = asString(command?.name);
              return name ? [{ name, description: asString(command?.description) ?? "" }] : [];
            }),
          },
        }
      : {}),
  };
}
