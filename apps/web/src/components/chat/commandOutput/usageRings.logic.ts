// FILE: usageRings.logic.ts
// Purpose: Pure ring selection for the usage card: Context from the thread's context window,
//          5h and Weekly from the provider's account windows (picked the same way the app-rail
//          rings pick them, so Claude and Antigravity read the right rows), and Claude's own
//          printed numbers as the fallback when live data is missing.

import type { ProviderKind } from "@saint/contracts";

import type { ClaudeUsageLimit, ClaudeUsageReport } from "~/lib/claudeUsageReport";
import { formatContextWindowTokens } from "~/lib/contextWindow";
import type { ProviderUsageDisplayRow } from "~/lib/providerUsageDisplay";

import {
  pickUsageWindowRow,
  railUsageRingTone,
  type RailUsageRingTone,
} from "../../AppRailUsage.logic";

export type UsageReportRingSource = "live" | "report" | "none";

export interface UsageReportRing {
  readonly id: string;
  readonly label: string;
  /** Used share, 0–100; null draws an empty ring labelled "—". */
  readonly usedPercent: number | null;
  readonly detail: string | null;
  readonly source: UsageReportRingSource;
  readonly tone: RailUsageRingTone | null;
}

export interface UsageReportRings {
  readonly primary: ReadonlyArray<UsageReportRing>;
  readonly extra: ReadonlyArray<UsageReportRing>;
}

/** Context usage as the card needs it; built from a live snapshot or a stored one. */
export interface UsageContextInput {
  readonly usedTokens: number | null;
  readonly maxTokens: number | null;
  readonly usedPercent: number | null;
}

function clampPercent(value: number): number {
  return Math.min(100, Math.max(0, value));
}

function ring(
  id: string,
  label: string,
  usedPercent: number | null,
  detail: string | null,
  source: UsageReportRingSource,
): UsageReportRing {
  // One decimal below 10% so a 1M context reads "2.5%" rather than "3%".
  const clamped = usedPercent === null ? null : clampPercent(usedPercent);
  const used =
    clamped === null ? null : clamped < 10 ? Math.round(clamped * 10) / 10 : Math.round(clamped);
  return {
    id,
    label,
    usedPercent: used,
    detail,
    source: used === null ? "none" : source,
    tone: used === null ? null : railUsageRingTone(100 - used),
  };
}

function reportResetDetail(limit: ClaudeUsageLimit): string | null {
  return limit.resetText ? `Resets ${limit.resetText}` : null;
}

function limitRing(
  id: string,
  label: string,
  liveRow: ProviderUsageDisplayRow | undefined,
  reportLimit: ClaudeUsageLimit | undefined,
): UsageReportRing {
  if (liveRow) {
    return ring(id, label, 100 - liveRow.remainingPercent, liveRow.resetText, "live");
  }
  if (reportLimit && reportLimit.usedPercent !== null) {
    return ring(id, label, reportLimit.usedPercent, reportResetDetail(reportLimit), "report");
  }
  return ring(id, label, null, null, "none");
}

export function formatContextDetail(context: UsageContextInput): string | null {
  if (context.usedTokens === null) return null;
  const used = formatContextWindowTokens(context.usedTokens);
  return context.maxTokens !== null && context.maxTokens > 0
    ? `${used} / ${formatContextWindowTokens(context.maxTokens)}`
    : `${used} tokens`;
}

export function deriveUsageReportRings(input: {
  provider: ProviderKind;
  /** Claude's printed report; its numbers back up missing live Claude rows only. */
  report: ClaudeUsageReport | null;
  liveRows: ReadonlyArray<ProviderUsageDisplayRow>;
  context: UsageContextInput | null;
}): UsageReportRings {
  const { provider, liveRows, context } = input;
  // A Claude report's numbers describe Claude's account, never another provider's rings.
  const report = provider === "claudeAgent" ? input.report : null;
  const contextRing =
    context && (context.usedPercent !== null || context.usedTokens !== null)
      ? ring("context", "Context", context.usedPercent, formatContextDetail(context), "live")
      : ring("context", "Context", null, null, "none");
  const fiveHour = limitRing(
    "five-hour",
    "5h",
    pickUsageWindowRow(liveRows, "5h", provider),
    report?.limits.find((limit) => limit.kind === "session"),
  );
  const weekly = limitRing(
    "weekly",
    "Weekly",
    pickUsageWindowRow(liveRows, "Weekly", provider),
    report?.limits.find((limit) => limit.kind === "weekAll"),
  );
  const extra = (report?.limits ?? [])
    .filter((limit) => limit.kind === "other")
    .map((limit, index) =>
      limitRing(
        `extra-${index}`,
        limit.shortLabel,
        liveRows.find((row) => row.label.toLowerCase() === limit.shortLabel.toLowerCase()),
        limit,
      ),
    );
  return { primary: [contextRing, fiveHour, weekly], extra };
}

export interface UsageGroupRow {
  readonly id: string;
  readonly label: string;
  readonly usedPercent: number;
  readonly resetText: string | null;
  readonly tone: RailUsageRingTone;
}

/**
 * Every account window as a bar, for providers whose models share pooled quotas
 * (Antigravity: the Gemini pool's plain `5h`/`Weekly` and named pools such as `Claude 5h`).
 */
export function deriveUsageGroupRows(
  provider: ProviderKind,
  rows: ReadonlyArray<ProviderUsageDisplayRow>,
): ReadonlyArray<UsageGroupRow> {
  if (provider !== "antigravity") return [];
  return rows.map((row) => {
    const named = / (5h|Weekly)$/.exec(row.label);
    const label = named
      ? `${row.label.slice(0, named.index)} models · ${named[1]}`
      : row.label === "5h" || row.label === "Weekly"
        ? `Gemini models · ${row.label}`
        : row.label;
    const usedPercent = Math.round(clampPercent(100 - row.remainingPercent));
    return {
      id: row.id,
      label,
      usedPercent,
      resetText: row.resetText,
      tone: railUsageRingTone(row.remainingPercent),
    };
  });
}
