// FILE: threadRetention.ts
// Purpose: Runs the server-side retention loop that archives inactive orchestration threads.
// Layer: Server maintenance
// Exports: retention constants, archive-root selection, and scoped job startup.

import {
  CommandId,
  type OrchestrationReadModel,
  type OrchestrationShellSnapshot,
  type ThreadId,
} from "@saint/contracts";
import { automationContinuationThreadId } from "@saint/shared/automationMode";
import {
  getRetentionArchiveRootIds as selectRetentionArchiveRootIds,
  THREAD_RETENTION_UNUSED_DAYS,
  THREAD_RETENTION_UNUSED_MS,
} from "@saint/shared/threadRetention";
import { Effect } from "effect";
import { randomUUID } from "node:crypto";

import { ServerConfig } from "./config";
import { GitCore } from "./git/Services/GitCore";
import { pruneProjectedArchivedManagedWorktrees } from "./managedWorktrees";
import type { OrchestrationEngineShape } from "./orchestration/Services/OrchestrationEngine";
import type { ProjectionSnapshotQueryShape } from "./orchestration/Services/ProjectionSnapshotQuery";
import {
  AutomationRepository,
  type AutomationRepositoryShape,
} from "./persistence/Services/AutomationRepository";
import { ServerLifecycleEvents } from "./serverLifecycleEvents";

// Stable prefix for retention commands. Older versions used it for reversible
// soft-deletes; current versions archive threads so users can restore them.
export const THREAD_RETENTION_COMMAND_ID_PREFIX = "thread-retention:";

export { THREAD_RETENTION_UNUSED_DAYS, THREAD_RETENTION_UNUSED_MS };
export const THREAD_RETENTION_INITIAL_SWEEP_DELAY_MS = 5 * 60 * 1000;
export const THREAD_RETENTION_SWEEP_INTERVAL_MS = 24 * 60 * 60 * 1000;
const THREAD_RETENTION_BATCH_SIZE = 25;
const THREAD_RETENTION_BATCH_PAUSE_MS = 50;

type RetentionMaintenanceState = "started" | "progress" | "completed" | "failed";

function listRetentionProtectedThreadIds(
  automationRepository: AutomationRepositoryShape,
): Effect.Effect<ReadonlySet<ThreadId>, unknown> {
  return automationRepository.list({ includeArchived: false }).pipe(
    Effect.map((result) => {
      const protectedThreadIds = new Set<ThreadId>();
      for (const definition of result.definitions) {
        // Any thread an enabled automation still continues, whether the user chose it
        // (heartbeat) or the automation created it for itself (dedicated).
        const continuationThreadId = automationContinuationThreadId(definition);
        if (definition.enabled && continuationThreadId !== null) {
          protectedThreadIds.add(continuationThreadId);
        }
      }
      return protectedThreadIds;
    }),
  );
}

function chunkThreadIds(
  threadIds: Iterable<ThreadId>,
  size = THREAD_RETENTION_BATCH_SIZE,
): ThreadId[][] {
  const chunks: ThreadId[][] = [];
  let chunk: ThreadId[] = [];
  for (const threadId of threadIds) {
    chunk.push(threadId);
    if (chunk.length < size) continue;
    chunks.push(chunk);
    chunk = [];
  }
  if (chunk.length > 0) {
    chunks.push(chunk);
  }
  return chunks;
}

const pauseBetweenRetentionBatches = Effect.sleep(THREAD_RETENTION_BATCH_PAUSE_MS);

const publishRetentionMaintenance = Effect.fn("publishRetentionMaintenance")(function* (
  state: RetentionMaintenanceState,
  details: {
    readonly deletedCount?: number;
    readonly totalCount?: number;
    readonly error?: string;
  } = {},
) {
  const lifecycleEvents = yield* ServerLifecycleEvents;
  yield* lifecycleEvents
    .publish({
      type: "maintenance",
      payload: {
        task: "thread-retention",
        state,
        at: new Date().toISOString(),
        ...details,
      },
    })
    .pipe(
      Effect.catch((error) =>
        Effect.logDebug("failed to publish thread retention maintenance event").pipe(
          Effect.annotateLogs({ state, error: String(error) }),
        ),
      ),
    );
});

export function getRetentionArchiveRootIds(
  readModel: Pick<OrchestrationReadModel, "threads"> | Pick<OrchestrationShellSnapshot, "threads">,
  nowMs = Date.now(),
  protectedThreadIds: ReadonlySet<ThreadId> = new Set(),
): ThreadId[] {
  return selectRetentionArchiveRootIds(readModel.threads, nowMs, protectedThreadIds);
}

export const runThreadRetentionSweep = Effect.fn("runThreadRetentionSweep")(function* (
  orchestrationEngine: OrchestrationEngineShape,
  projectionSnapshotQuery: ProjectionSnapshotQueryShape,
  automationRepository: AutomationRepositoryShape,
  pruneArchivedManagedWorktrees: Effect.Effect<void, unknown>,
) {
  const shellSnapshot = yield* projectionSnapshotQuery.getShellSnapshot();
  const protectedThreadIds = yield* listRetentionProtectedThreadIds(automationRepository);
  const archiveRootIds = getRetentionArchiveRootIds(shellSnapshot, Date.now(), protectedThreadIds);
  const totalCandidateCount = archiveRootIds.length;
  let archivedCount = 0;

  if (archiveRootIds.length > 0) {
    yield* publishRetentionMaintenance("started", {
      deletedCount: archivedCount,
      totalCount: totalCandidateCount,
    });
    yield* Effect.logInfo("archiving inactive orchestration threads").pipe(
      Effect.annotateLogs({ count: archiveRootIds.length }),
    );
  }

  yield* Effect.forEach(
    chunkThreadIds(archiveRootIds),
    (threadBatch) =>
      Effect.forEach(
        threadBatch,
        (threadId) =>
          orchestrationEngine
            .dispatch({
              type: "thread.archive",
              commandId: CommandId.makeUnsafe(
                `${THREAD_RETENTION_COMMAND_ID_PREFIX}${randomUUID()}`,
              ),
              threadId,
            })
            .pipe(
              Effect.tap(() =>
                Effect.sync(() => {
                  archivedCount += 1;
                }),
              ),
              Effect.catch((error) =>
                Effect.logWarning("failed to archive inactive thread during retention sweep").pipe(
                  Effect.annotateLogs({
                    threadId,
                    error: String(error),
                  }),
                ),
              ),
            ),
        { concurrency: 1 },
      ).pipe(
        Effect.tap(() =>
          publishRetentionMaintenance("progress", {
            deletedCount: archivedCount,
            totalCount: totalCandidateCount,
          }),
        ),
        Effect.tap(() => pauseBetweenRetentionBatches),
      ),
    { concurrency: 1 },
  ).pipe(Effect.asVoid);

  // Snapshot expiry must advance even on days with no newly archived threads.
  yield* pruneArchivedManagedWorktrees.pipe(
    Effect.catch((error) =>
      Effect.logWarning("managed worktree retention failed after thread retention sweep", {
        error: error instanceof Error ? error.message : String(error),
      }),
    ),
  );

  if (totalCandidateCount > 0) {
    yield* publishRetentionMaintenance("completed", {
      deletedCount: archivedCount,
      totalCount: totalCandidateCount,
    });
  }
});

export const startThreadRetentionJob = Effect.fn("startThreadRetentionJob")(function* (
  orchestrationEngine: OrchestrationEngineShape,
  projectionSnapshotQuery: ProjectionSnapshotQueryShape,
) {
  const automationRepository = yield* AutomationRepository;
  const config = yield* ServerConfig;
  const git = yield* GitCore;
  const pruneArchivedManagedWorktrees = pruneProjectedArchivedManagedWorktrees({
    homeDir: config.homeDir,
    worktreesDir: config.worktreesDir,
    snapshotQuery: projectionSnapshotQuery,
    git,
  }).pipe(Effect.asVoid);
  // Give startup/projection bootstrap a short settling window, then run one
  // archive pass promptly so desktop installs do not need to stay open for 24 hours.
  yield* Effect.gen(function* () {
    yield* Effect.sleep(THREAD_RETENTION_INITIAL_SWEEP_DELAY_MS);
    yield* runThreadRetentionSweep(
      orchestrationEngine,
      projectionSnapshotQuery,
      automationRepository,
      pruneArchivedManagedWorktrees,
    );
    yield* Effect.forever(
      Effect.sleep(THREAD_RETENTION_SWEEP_INTERVAL_MS).pipe(
        Effect.flatMap(() =>
          runThreadRetentionSweep(
            orchestrationEngine,
            projectionSnapshotQuery,
            automationRepository,
            pruneArchivedManagedWorktrees,
          ),
        ),
      ),
      { disableYield: true },
    );
  }).pipe(Effect.forkScoped);
});
