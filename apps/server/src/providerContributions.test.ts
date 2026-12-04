// FILE: providerContributions.test.ts
// Purpose: Coverage for the per-provider usage contributions: pure window
// aggregation plus the SQL against the migrated SQLite schema.
// Layer: Server stats tests

import * as NodeServices from "@effect/platform-node/NodeServices";
import type { ProviderInstanceId } from "@saint/contracts";
import { Effect, Layer } from "effect";
import * as SqlClient from "effect/unstable/sql/SqlClient";
import { describe, expect, it } from "vitest";

import { SqlitePersistenceMemory } from "./persistence/Layers/Sqlite";
import {
  buildContributionWindow,
  buildProviderContributions,
  type ContributionTurnRow,
  makeProviderContributionsQuery,
  ProviderContributionsQuery,
  turnMatchesProvider,
} from "./providerContributions";

const MINUTE_MS = 60_000;
const HOUR_MS = 60 * MINUTE_MS;
const NOW = Date.parse("2026-10-01T12:00:00.000Z");
const asProviderInstanceId = (value: string): ProviderInstanceId => value as ProviderInstanceId;

function iso(ms: number): string {
  return new Date(ms).toISOString();
}

function turn(
  overrides: Partial<ContributionTurnRow> & { readonly threadId: string; readonly atMs: number },
): ContributionTurnRow {
  const { atMs, ...rest } = overrides;
  return {
    requestedAt: iso(atMs),
    startedAt: iso(atMs),
    completedAt: iso(atMs + 5 * MINUTE_MS),
    state: "completed",
    provider: "antigravity",
    instanceId: null,
    model: "gemini-3-pro",
    projectId: "project-app",
    projectTitle: "App",
    contextTokens: null,
    ...rest,
  };
}

// thread-long: 9 turns in 9 distinct hours today. thread-big: one 200k-context
// turn running alongside thread-long's latest turn. thread-old: 3 days ago.
const FIXTURE_ROWS: ReadonlyArray<ContributionTurnRow> = [
  ...Array.from({ length: 9 }, (_, hour) =>
    turn({ threadId: "thread-long", atMs: NOW - hour * HOUR_MS - 30 * MINUTE_MS }),
  ),
  turn({
    threadId: "thread-big",
    atMs: NOW - 29 * MINUTE_MS,
    model: "gemini-3-flash",
    projectId: null,
    projectTitle: null,
    contextTokens: 200_000,
  }),
  turn({
    threadId: "thread-old",
    atMs: NOW - 3 * 24 * HOUR_MS,
    projectId: "project-lib",
    projectTitle: "Lib",
    contextTokens: 100_000,
  }),
  turn({ threadId: "thread-codex", atMs: NOW - HOUR_MS, provider: "codex", model: "gpt-5" }),
];

describe("turnMatchesProvider", () => {
  it("matches by provider, inferring legacy rows from the model", () => {
    expect(
      turnMatchesProvider(
        { provider: "antigravity", instanceId: null, model: null },
        "antigravity",
      ),
    ).toBe(true);
    expect(
      turnMatchesProvider(
        { provider: null, instanceId: null, model: "gemini-3-pro" },
        "antigravity",
      ),
    ).toBe(true);
    expect(
      turnMatchesProvider({ provider: "codex", instanceId: null, model: "gpt-5" }, "antigravity"),
    ).toBe(false);
  });

  it("treats a turn without a recorded instance as the default instance", () => {
    const unrecorded = { provider: "antigravity", instanceId: null, model: null };
    const work = { provider: "antigravity", instanceId: "antigravity-work", model: null };
    expect(turnMatchesProvider(unrecorded, "antigravity", "antigravity")).toBe(true);
    expect(turnMatchesProvider(unrecorded, "antigravity", "antigravity-work")).toBe(false);
    expect(turnMatchesProvider(work, "antigravity", "antigravity-work")).toBe(true);
    expect(turnMatchesProvider(work, "antigravity", "antigravity")).toBe(false);
  });
});

describe("buildProviderContributions", () => {
  it("aggregates the 24-hour and 7-day windows for one provider", () => {
    const result = buildProviderContributions({
      provider: "antigravity",
      utcOffsetMinutes: 0,
      rows: FIXTURE_ROWS,
      nowMs: NOW,
    });

    expect(result.provider).toBe("antigravity");
    expect(result.generatedAt).toBe(iso(NOW));
    expect(result.windows).toEqual([
      {
        window: "24h",
        turnCount: 10,
        sessionCount: 2,
        longSessionPercent: 90,
        highContextPercent: 10,
        peakConcurrentSessions: 2,
        topProjects: [{ name: "App", percent: 90, count: 9 }],
        topModels: [
          { name: "gemini-3-pro", percent: 90, count: 9 },
          { name: "gemini-3-flash", percent: 10, count: 1 },
        ],
      },
      {
        window: "7d",
        turnCount: 11,
        sessionCount: 3,
        longSessionPercent: 81.8,
        highContextPercent: 9.1,
        peakConcurrentSessions: 2,
        topProjects: [
          { name: "App", percent: 81.8, count: 9 },
          { name: "Lib", percent: 9.1, count: 1 },
        ],
        topModels: [
          { name: "gemini-3-pro", percent: 90.9, count: 10 },
          { name: "gemini-3-flash", percent: 9.1, count: 1 },
        ],
      },
    ]);
  });

  it("returns empty windows when the provider has no turns", () => {
    const result = buildProviderContributions({
      provider: "grok",
      utcOffsetMinutes: 0,
      rows: FIXTURE_ROWS,
      nowMs: NOW,
    });
    expect(result.windows.map((window) => window.turnCount)).toEqual([0, 0]);
    expect(result.windows[0]).toMatchObject({
      sessionCount: 0,
      longSessionPercent: 0,
      highContextPercent: 0,
      peakConcurrentSessions: 0,
      topProjects: [],
      topModels: [],
    });
  });
});

describe("buildContributionWindow", () => {
  const windowFor = (rows: ReadonlyArray<ContributionTurnRow>, utcOffsetMinutes = 0) =>
    buildContributionWindow({
      window: "24h",
      durationMs: 24 * HOUR_MS,
      provider: "antigravity",
      utcOffsetMinutes,
      rows,
      nowMs: NOW,
    });

  it("counts distinct clock hours in the caller's local time", () => {
    // 7 distinct UTC hours, but 8 distinct hours at UTC+00:30.
    const start = Date.parse("2026-10-01T00:10:00.000Z");
    const rows = [
      turn({ threadId: "t", atMs: start }),
      ...Array.from({ length: 7 }, (_, index) =>
        turn({ threadId: "t", atMs: start + 40 * MINUTE_MS + index * HOUR_MS }),
      ),
    ];
    expect(windowFor(rows, 0).longSessionPercent).toBe(0);
    expect(windowFor(rows, 30).longSessionPercent).toBe(100);
  });

  it("counts running turns toward concurrency, but not stale ones", () => {
    const running = turn({
      threadId: "running",
      atMs: NOW - 45 * MINUTE_MS,
      completedAt: null,
      state: "running",
    });
    const stale = turn({
      threadId: "stale",
      atMs: NOW - 2 * 24 * HOUR_MS,
      completedAt: null,
      state: "running",
    });
    const recent = turn({ threadId: "recent", atMs: NOW - 5 * MINUTE_MS });
    expect(windowFor([running, recent]).peakConcurrentSessions).toBe(2);
    // The stale turn falls outside the 24h window, so it never counts here;
    // in a 7-day window it occupies only the bucket it was requested in.
    expect(
      buildContributionWindow({
        window: "7d",
        durationMs: 7 * 24 * HOUR_MS,
        provider: "antigravity",
        utcOffsetMinutes: 0,
        rows: [stale, recent],
        nowMs: NOW,
      }).peakConcurrentSessions,
    ).toBe(1);
  });

  it("keeps two turns of the same thread in one bucket as one session", () => {
    const rows = [
      turn({ threadId: "same", atMs: NOW - 9 * MINUTE_MS }),
      turn({ threadId: "same", atMs: NOW - 8 * MINUTE_MS }),
    ];
    expect(windowFor(rows).peakConcurrentSessions).toBe(1);
  });
});

// ── SQL ────────────────────────────────────────────────────────────────

function runQueryTest<A, E>(
  effect: Effect.Effect<A, E, ProviderContributionsQuery | SqlClient.SqlClient>,
) {
  const layer = Layer.effect(
    ProviderContributionsQuery,
    makeProviderContributionsQuery({ now: () => NOW }),
  ).pipe(Layer.provideMerge(SqlitePersistenceMemory), Layer.provide(NodeServices.layer));
  return effect.pipe(Effect.provide(layer), Effect.scoped, Effect.runPromise);
}

const seed = Effect.gen(function* () {
  const sql = yield* SqlClient.SqlClient;
  yield* sql`
    INSERT INTO projection_projects (
      project_id, title, workspace_root, scripts_json, kind, created_at, updated_at, deleted_at
    )
    VALUES
      ('project-app', 'App', '/work/app', '{}', 'project',
        '2026-09-01T09:00:00.000Z', '2026-09-01T09:00:00.000Z', NULL),
      ('project-chat', 'Busy chat', '/chats/busy', '{}', 'chat',
        '2026-09-01T09:00:00.000Z', '2026-09-01T09:00:00.000Z', NULL)
  `;
  yield* sql`
    INSERT INTO projection_threads (
      thread_id, project_id, title, model_selection_json, runtime_mode,
      interaction_mode, env_mode, created_at, updated_at, deleted_at, archived_at, creation_source
    )
    VALUES
      ('thread-ag', 'project-app', 'Agy work',
        '{"provider":"antigravity","instanceId":"antigravity-work","model":"gemini-3-flash"}',
        'full-access', 'default', 'local',
        '2026-09-30T09:00:00.000Z', '2026-10-01T11:00:00.000Z', NULL,
        '2026-10-01T11:30:00.000Z', NULL),
      ('thread-chat', 'project-chat', 'Chat', '{"provider":"antigravity","model":"gemini-3-pro"}',
        'full-access', 'default', 'local',
        '2026-10-01T10:00:00.000Z', '2026-10-01T10:30:00.000Z', NULL, NULL, NULL),
      ('thread-sub', 'project-app', 'Subagent', '{"provider":"antigravity","model":"gemini-3-pro"}',
        'full-access', 'default', 'local',
        '2026-10-01T10:00:00.000Z', '2026-10-01T10:30:00.000Z', NULL, NULL, 'provider_native'),
      ('thread-codex', 'project-app', 'Codex', '{"provider":"codex","model":"gpt-5-codex"}',
        'full-access', 'default', 'local',
        '2026-10-01T10:00:00.000Z', '2026-10-01T10:30:00.000Z', NULL, NULL, NULL)
  `;
  yield* sql`
    INSERT INTO projection_thread_messages (
      message_id, thread_id, turn_id, role, text, is_streaming, source, dispatch_origin,
      created_at, updated_at
    )
    VALUES
      ('m-ag1', 'thread-ag', 'turn-ag1', 'user', 'one', 0, 'native', 'user',
        '2026-10-01T10:00:00.000Z', '2026-10-01T10:00:00.000Z'),
      ('m-ag2', 'thread-ag', 'turn-ag2', 'user', 'two', 0, 'native', NULL,
        '2026-10-01T11:00:00.000Z', '2026-10-01T11:00:00.000Z'),
      ('m-ag-old', 'thread-ag', 'turn-ag-old', 'user', 'old', 0, 'native', 'user',
        '2026-09-20T11:00:00.000Z', '2026-09-20T11:00:00.000Z'),
      ('m-ag-auto', 'thread-ag', 'turn-ag-auto', 'user', 'auto', 0, 'native', 'automation',
        '2026-10-01T11:10:00.000Z', '2026-10-01T11:10:00.000Z'),
      ('m-chat', 'thread-chat', 'turn-chat', 'user', 'hi', 0, 'native', 'user',
        '2026-10-01T11:02:00.000Z', '2026-10-01T11:02:00.000Z'),
      ('m-sub', 'thread-sub', 'turn-sub', 'user', 'sub', 0, 'native', 'user',
        '2026-10-01T11:03:00.000Z', '2026-10-01T11:03:00.000Z'),
      ('m-codex', 'thread-codex', 'turn-codex', 'user', 'cx', 0, 'native', 'user',
        '2026-10-01T11:04:00.000Z', '2026-10-01T11:04:00.000Z')
  `;
  // turn-ag1 ran with gemini-3-pro; turn-ag2 has no turn-start selection and
  // falls back to the thread's gemini-3-flash.
  yield* sql`
    INSERT INTO orchestration_events (
      event_id, aggregate_kind, stream_id, stream_version, event_type,
      occurred_at, actor_kind, payload_json, metadata_json
    )
    VALUES
      ('e-ag1', 'thread', 'thread-ag', 1, 'thread.turn-start-requested', '2026-10-01T10:00:00.000Z',
        'client', '{"threadId":"thread-ag","messageId":"m-ag1","modelSelection":{"provider":"antigravity","instanceId":"antigravity-work","model":"gemini-3-pro"}}', '{}')
  `;
  yield* sql`
    INSERT INTO projection_turns (
      thread_id, turn_id, pending_message_id, state, requested_at, started_at, completed_at,
      checkpoint_files_json
    )
    VALUES
      ('thread-ag', 'turn-ag1', 'm-ag1', 'completed', '2026-10-01T10:00:00.000Z',
        '2026-10-01T10:00:00.000Z', '2026-10-01T10:05:00.000Z', '[]'),
      ('thread-ag', 'turn-ag2', 'm-ag2', 'completed', '2026-10-01T11:00:00.000Z',
        '2026-10-01T11:00:00.000Z', '2026-10-01T11:06:00.000Z', '[]'),
      ('thread-ag', 'turn-ag-old', 'm-ag-old', 'completed', '2026-09-20T11:00:00.000Z',
        '2026-09-20T11:00:00.000Z', '2026-09-20T11:05:00.000Z', '[]'),
      ('thread-ag', 'turn-ag-auto', 'm-ag-auto', 'completed', '2026-10-01T11:10:00.000Z',
        '2026-10-01T11:10:00.000Z', '2026-10-01T11:15:00.000Z', '[]'),
      ('thread-chat', 'turn-chat', 'm-chat', 'completed', '2026-10-01T11:02:00.000Z',
        '2026-10-01T11:02:00.000Z', '2026-10-01T11:04:00.000Z', '[]'),
      ('thread-sub', 'turn-sub', 'm-sub', 'completed', '2026-10-01T11:03:00.000Z',
        '2026-10-01T11:03:00.000Z', '2026-10-01T11:04:00.000Z', '[]'),
      ('thread-codex', 'turn-codex', 'm-codex', 'completed', '2026-10-01T11:04:00.000Z',
        '2026-10-01T11:04:00.000Z', '2026-10-01T11:05:00.000Z', '[]')
  `;
  // turn-ag2's latest snapshot is 160k (above the threshold); turn-ag1's is 120k.
  yield* sql`
    INSERT INTO projection_thread_activities (
      activity_id, thread_id, turn_id, tone, kind, summary, payload_json, sequence, created_at
    )
    VALUES
      ('x-ag1', 'thread-ag', 'turn-ag1', 'info', 'context-window.updated', 'tokens',
        '{"usedTokens":120000}', 1, '2026-10-01T10:04:00.000Z'),
      ('x-ag2a', 'thread-ag', 'turn-ag2', 'info', 'context-window.updated', 'tokens',
        '{"usedTokens":90000}', 2, '2026-10-01T11:01:00.000Z'),
      ('x-ag2b', 'thread-ag', 'turn-ag2', 'info', 'context-window.updated', 'tokens',
        '{"usedTokens":160000}', 3, '2026-10-01T11:05:00.000Z')
  `;
});

describe("ProviderContributionsQuery", () => {
  it("reads user turns for the provider from the projection DB", async () => {
    const result = await runQueryTest(
      Effect.gen(function* () {
        yield* seed;
        return yield* (yield* ProviderContributionsQuery).getProviderContributions({
          provider: "antigravity",
          utcOffsetMinutes: 0,
        });
      }),
    );

    // Counted: turn-ag1, turn-ag2 (archived thread), turn-chat. Left out: the
    // automation turn, the subagent thread, Codex, and the 11-day-old turn.
    expect(result.windows[1]).toEqual({
      window: "7d",
      turnCount: 3,
      sessionCount: 2,
      longSessionPercent: 0,
      highContextPercent: 33.3,
      peakConcurrentSessions: 2,
      topProjects: [{ name: "App", percent: 66.7, count: 2 }],
      topModels: [
        { name: "gemini-3-pro", percent: 66.7, count: 2 },
        { name: "gemini-3-flash", percent: 33.3, count: 1 },
      ],
    });
  });

  it("limits the result to one provider instance when given", async () => {
    const result = await runQueryTest(
      Effect.gen(function* () {
        yield* seed;
        const query = yield* ProviderContributionsQuery;
        return {
          work: yield* query.getProviderContributions({
            provider: "antigravity",
            instanceId: asProviderInstanceId("antigravity-work"),
            utcOffsetMinutes: 0,
          }),
          fallback: yield* query.getProviderContributions({
            provider: "antigravity",
            instanceId: asProviderInstanceId("antigravity"),
            utcOffsetMinutes: 0,
          }),
        };
      }),
    );

    expect(result.work.windows[0]?.turnCount).toBe(2);
    expect(result.fallback.windows[0]?.turnCount).toBe(1);
  });
});
