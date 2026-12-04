// FILE: providerContributions.ts
// Purpose: "What's contributing to your usage" for one provider over the last
// 24 hours and 7 days, computed from Saint's local projection DB. Used for
// providers that publish no such report of their own (Antigravity). Only work
// this Saint home ran is visible.
// Layer: server stats query service (SqlClient). Read-only.

import type {
  ProviderContributions,
  ProviderContributionShare,
  ProviderContributionWindow,
  ProviderKind,
  StatsGetProviderContributionsInput,
} from "@saint/contracts";
import { defaultInstanceIdForProvider } from "@saint/shared/providerInstances";
import { Effect, Layer, ServiceMap } from "effect";
import * as SqlClient from "effect/unstable/sql/SqlClient";

import {
  nonEmptyString,
  normalizeProviderKind,
  num,
  percent1,
  turnModelSelectionCte,
} from "./profileStats";
import { recapModelName, turnProviderModelColumns, turnRunSpan } from "./recapStats";

const MINUTE_MS = 60_000;
const HOUR_MS = 60 * MINUTE_MS;
const DAY_MS = 24 * HOUR_MS;
const CONCURRENCY_BUCKET_MS = 10 * MINUTE_MS;
const LONG_SESSION_MIN_CLOCK_HOURS = 8;
const HIGH_CONTEXT_TOKENS = 150_000;
const TOP_LIMIT = 5;
// A turn with no end counts as running only if it started within a day, so a
// legacy row no restart ever closed cannot hold a concurrency bucket for days.
const RUNNING_TURN_LOOKBACK_MS = DAY_MS;

export const PROVIDER_CONTRIBUTION_WINDOWS = [
  { window: "24h", durationMs: DAY_MS },
  { window: "7d", durationMs: 7 * DAY_MS },
] as const satisfies ReadonlyArray<{
  readonly window: ProviderContributionWindow["window"];
  readonly durationMs: number;
}>;

const LONGEST_WINDOW_MS = Math.max(
  ...PROVIDER_CONTRIBUTION_WINDOWS.map((entry) => entry.durationMs),
);

/** One user-dispatched turn requested inside the longest window. */
export interface ContributionTurnRow {
  readonly threadId: string;
  readonly requestedAt: string | null;
  readonly startedAt: string | null;
  readonly completedAt: string | null;
  readonly state: string | null;
  readonly provider: string | null;
  readonly instanceId: string | null;
  readonly model: string | null;
  /** Set only for real projects (not per-chat or Studio containers). */
  readonly projectId: string | null;
  readonly projectTitle: string | null;
  /** `usedTokens` of the turn's latest `context-window.updated` activity. */
  readonly contextTokens: number | null;
}

// ── Pure helpers ───────────────────────────────────────────────────────

/**
 * Whether a turn belongs to the requested provider (and instance, when given).
 * A turn with no recorded instance, or one recorded as the bare provider kind,
 * ran on the provider's default instance.
 */
export function turnMatchesProvider(
  row: Pick<ContributionTurnRow, "provider" | "instanceId" | "model">,
  provider: ProviderKind,
  instanceId?: string,
): boolean {
  if (normalizeProviderKind(row.provider, row.model) !== provider) return false;
  if (instanceId === undefined) return true;
  const recorded = nonEmptyString(row.instanceId) ?? defaultInstanceIdForProvider(provider);
  return recorded === instanceId;
}

function topShares(
  counts: ReadonlyMap<string, { readonly name: string; count: number }>,
  turnCount: number,
): ProviderContributionShare[] {
  return [...counts.values()]
    .toSorted((left, right) => right.count - left.count || left.name.localeCompare(right.name))
    .slice(0, TOP_LIMIT)
    .map(({ name, count }) => ({ name, count, percent: percent1(count, turnCount) }));
}

function countInto(
  counts: Map<string, { readonly name: string; count: number }>,
  key: string,
  name: string,
): void {
  const existing = counts.get(key);
  if (existing) existing.count += 1;
  else counts.set(key, { name, count: 1 });
}

/**
 * The 10-minute buckets a turn occupied, clipped to `[fromMs, nowMs]`. A turn
 * that never reported a run span occupies the bucket it was requested in.
 */
function concurrencyBuckets(
  row: ContributionTurnRow,
  requestedMs: number,
  fromMs: number,
  nowMs: number,
): { readonly first: number; readonly last: number } {
  let span = turnRunSpan(row, nowMs);
  if (
    span &&
    !Number.isFinite(Date.parse(row.completedAt ?? "")) &&
    nowMs - span.startMs > RUNNING_TURN_LOOKBACK_MS
  ) {
    span = null;
  }
  const startMs = Math.max(fromMs, span?.startMs ?? requestedMs);
  const endMs = Math.min(nowMs, Math.max(startMs, span?.endMs ?? requestedMs));
  const first = Math.floor(startMs / CONCURRENCY_BUCKET_MS);
  // A span ending exactly on a boundary does not occupy the next bucket.
  const last = Math.max(first, Math.ceil(endMs / CONCURRENCY_BUCKET_MS) - 1);
  return { first, last };
}

export function buildContributionWindow(input: {
  readonly window: ProviderContributionWindow["window"];
  readonly durationMs: number;
  readonly provider: ProviderKind;
  readonly utcOffsetMinutes: number;
  readonly rows: ReadonlyArray<ContributionTurnRow>;
  readonly nowMs: number;
}): ProviderContributionWindow {
  const fromMs = input.nowMs - input.durationMs;
  const offsetMs = Math.trunc(input.utcOffsetMinutes) * MINUTE_MS;

  const turnsByThread = new Map<string, number>();
  const clockHoursByThread = new Map<string, Set<number>>();
  const threadsByBucket = new Map<number, Set<string>>();
  const projects = new Map<string, { readonly name: string; count: number }>();
  const models = new Map<string, { readonly name: string; count: number }>();
  let turnCount = 0;
  let highContextTurns = 0;

  for (const row of input.rows) {
    const requestedMs = Date.parse(row.requestedAt ?? "");
    // No upper bound: a turn stamped slightly ahead of this clock is still recent.
    if (!Number.isFinite(requestedMs) || requestedMs < fromMs) continue;
    turnCount += 1;
    turnsByThread.set(row.threadId, (turnsByThread.get(row.threadId) ?? 0) + 1);

    const hours = clockHoursByThread.get(row.threadId) ?? new Set<number>();
    hours.add(Math.floor((requestedMs + offsetMs) / HOUR_MS));
    clockHoursByThread.set(row.threadId, hours);

    const contextTokens = row.contextTokens === null ? null : num(row.contextTokens);
    if (contextTokens !== null && contextTokens > HIGH_CONTEXT_TOKENS) highContextTurns += 1;

    const { first, last } = concurrencyBuckets(row, requestedMs, fromMs, input.nowMs);
    for (let bucket = first; bucket <= last; bucket += 1) {
      const threads = threadsByBucket.get(bucket) ?? new Set<string>();
      threads.add(row.threadId);
      threadsByBucket.set(bucket, threads);
    }

    const projectId = nonEmptyString(row.projectId);
    const projectTitle = nonEmptyString(row.projectTitle);
    if (projectId && projectTitle) countInto(projects, projectId, projectTitle);

    const model = recapModelName(input.provider, row.model);
    if (model !== "unknown") countInto(models, model, model);
  }

  let longSessionTurns = 0;
  for (const [threadId, hours] of clockHoursByThread) {
    if (hours.size >= LONG_SESSION_MIN_CLOCK_HOURS) {
      longSessionTurns += turnsByThread.get(threadId) ?? 0;
    }
  }
  let peakConcurrentSessions = 0;
  for (const threads of threadsByBucket.values()) {
    peakConcurrentSessions = Math.max(peakConcurrentSessions, threads.size);
  }

  return {
    window: input.window,
    turnCount,
    sessionCount: turnsByThread.size,
    longSessionPercent: percent1(longSessionTurns, turnCount),
    highContextPercent: percent1(highContextTurns, turnCount),
    peakConcurrentSessions,
    topProjects: topShares(projects, turnCount),
    topModels: topShares(models, turnCount),
  };
}

export function buildProviderContributions(input: {
  readonly provider: ProviderKind;
  readonly instanceId?: string | undefined;
  readonly utcOffsetMinutes: number;
  readonly rows: ReadonlyArray<ContributionTurnRow>;
  readonly nowMs: number;
}): ProviderContributions {
  const rows = input.rows.filter((row) =>
    turnMatchesProvider(row, input.provider, input.instanceId),
  );
  return {
    generatedAt: new Date(input.nowMs).toISOString(),
    provider: input.provider,
    windows: PROVIDER_CONTRIBUTION_WINDOWS.map(({ window, durationMs }) =>
      buildContributionWindow({
        window,
        durationMs,
        provider: input.provider,
        utcOffsetMinutes: input.utcOffsetMinutes,
        rows,
        nowMs: input.nowMs,
      }),
    ),
  };
}

// ── Service ────────────────────────────────────────────────────────────

export interface ProviderContributionsQueryShape {
  readonly getProviderContributions: (
    input: StatsGetProviderContributionsInput,
  ) => Effect.Effect<ProviderContributions, unknown>;
}

export class ProviderContributionsQuery extends ServiceMap.Service<
  ProviderContributionsQuery,
  ProviderContributionsQueryShape
>()("saint/providerContributions/ProviderContributionsQuery") {}

export const makeProviderContributionsQuery = (options: { readonly now?: () => number } = {}) =>
  Effect.gen(function* () {
    const sql = yield* SqlClient.SqlClient;
    const now = options.now ?? Date.now;

    // Every user-dispatched turn requested in the longest window (range scan on
    // idx_projection_turns_requested_at), with the provider, instance, and model
    // it ran with, its real project, and its latest context-window usage. The
    // provider filter runs in TS so legacy rows resolve through the same
    // normalization profile stats use. Archived threads count; subagent
    // (provider-native child) threads do not, since their parent turn covers
    // that work. Purged threads are gone: the deletion archive keeps no turn times.
    const queryTurns = (fromIso: string) =>
      sql<ContributionTurnRow>`
        WITH window_turns AS (
          SELECT
            pt.thread_id,
            pt.turn_id,
            pt.requested_at,
            pt.started_at,
            pt.completed_at,
            pt.state
          FROM projection_turns pt
          JOIN projection_threads th ON th.thread_id = pt.thread_id
          LEFT JOIN projection_thread_messages pm
            ON pm.thread_id = pt.thread_id
           AND pm.message_id = pt.pending_message_id
          WHERE pt.turn_id IS NOT NULL
            AND pt.requested_at >= ${fromIso}
            AND COALESCE(th.creation_source, '') != 'provider_native'
            AND (pm.dispatch_origin IS NULL OR pm.dispatch_origin = 'user')
        ),
        turn_model AS (
          ${turnModelSelectionCte(sql, {
            threadIdsQuery: sql`SELECT DISTINCT thread_id FROM window_turns`,
          })}
        ),
        -- Latest usage snapshot per turn. Activities of a turn requested in the
        -- window are written after it started, so the time bound is safe.
        turn_context AS (
          SELECT thread_id, turn_id, used_tokens
          FROM (
            SELECT
              a.thread_id AS thread_id,
              a.turn_id AS turn_id,
              CAST(json_extract(a.payload_json, '$.usedTokens') AS INTEGER) AS used_tokens,
              ROW_NUMBER() OVER (
                PARTITION BY a.thread_id, a.turn_id
                ORDER BY a.sequence DESC, a.created_at DESC, a.activity_id DESC
              ) AS rn
            FROM projection_thread_activities a
            WHERE a.kind = 'context-window.updated'
              AND a.thread_id IN (SELECT DISTINCT thread_id FROM window_turns)
              AND a.created_at >= ${fromIso}
              AND a.turn_id IS NOT NULL
              AND json_extract(a.payload_json, '$.usedTokens') IS NOT NULL
          )
          WHERE rn = 1
        )
        SELECT
          wt.thread_id AS threadId,
          wt.requested_at AS requestedAt,
          wt.started_at AS startedAt,
          wt.completed_at AS completedAt,
          wt.state AS state,
          ${turnProviderModelColumns(sql)},
          COALESCE(
            tm.instanceId,
            CASE WHEN json_valid(th.model_selection_json)
              THEN json_extract(th.model_selection_json, '$.instanceId') END,
            s.provider_instance_id
          ) AS instanceId,
          p.project_id AS projectId,
          p.title AS projectTitle,
          tc.used_tokens AS contextTokens
        FROM window_turns wt
        JOIN projection_threads th ON th.thread_id = wt.thread_id
        LEFT JOIN turn_model tm ON tm.thread_id = wt.thread_id AND tm.turn_id = wt.turn_id
        LEFT JOIN projection_thread_sessions s ON s.thread_id = wt.thread_id
        LEFT JOIN turn_context tc ON tc.thread_id = wt.thread_id AND tc.turn_id = wt.turn_id
        LEFT JOIN projection_projects p
          ON p.project_id = th.project_id
         AND p.kind = 'project'
         AND p.deleted_at IS NULL
      `;

    const getProviderContributions: ProviderContributionsQueryShape["getProviderContributions"] = (
      input,
    ) =>
      Effect.gen(function* () {
        const nowMs = now();
        const rows = yield* queryTurns(new Date(nowMs - LONGEST_WINDOW_MS).toISOString());
        return buildProviderContributions({
          provider: input.provider,
          instanceId: input.instanceId,
          utcOffsetMinutes: input.utcOffsetMinutes,
          rows,
          nowMs,
        });
      });

    return { getProviderContributions } satisfies ProviderContributionsQueryShape;
  });

export const ProviderContributionsQueryLive = Layer.effect(
  ProviderContributionsQuery,
  makeProviderContributionsQuery(),
);
