// FILE: threadCleanup.ts
// Purpose: Evaluates and runs 7-day inactive thread cleanup across this computer and connected remote hosts.
// Layer: Web orchestration helper
// Exports: collectRetentionCandidatesFromHostState, summarizeCleanupCandidates,
//          formatCleanupStatusSummary, cleanUpInactiveThreadsAcrossHosts

import type { NativeApi, ThreadId } from "@saint/contracts";
import { automationContinuationThreadId } from "@saint/shared/automationMode";
import {
  LOCAL_HOST_ID,
  unscopeThread,
  type HostId,
  type ScopedThreadId,
} from "@saint/shared/hostId";
import { pluralize } from "@saint/shared/text";
import {
  getRetentionArchiveRootIds,
  THREAD_RETENTION_UNUSED_DAYS,
  THREAD_RETENTION_UNUSED_MS,
  type RetentionThreadCandidate,
} from "@saint/shared/threadRetention";

import type { AppState } from "~/storeState";
import { archiveThreadFromClient } from "./threadArchive";

export { THREAD_RETENTION_UNUSED_DAYS, THREAD_RETENTION_UNUSED_MS };

export interface CleanupHostTarget {
  readonly hostId: HostId;
  readonly label: string;
  readonly isRemote: boolean;
  readonly api:
    | (Pick<NativeApi, "orchestration"> & {
        readonly automation?: Pick<NativeApi["automation"], "list"> | undefined;
      })
    | null
    | undefined;
  readonly fallbackState?: AppState | undefined;
}

export interface CleanupCandidatesSummary {
  readonly totalCount: number;
  readonly localCount: number;
  readonly remoteCount: number;
  readonly byHost: ReadonlyArray<{
    readonly hostId: HostId;
    readonly isRemote: boolean;
    readonly count: number;
  }>;
}

export interface CleanupHostFailure {
  readonly hostId: HostId;
  readonly hostLabel: string;
  readonly error: string;
}

export interface CleanupHostResult {
  readonly hostId: HostId;
  readonly hostLabel: string;
  readonly isRemote: boolean;
  readonly archivedCount: number;
  readonly failedCount: number;
}

export type CleanupInactiveThreadsResult =
  | {
      readonly status: "nothing-to-clean";
      readonly archivedCount: number;
      readonly hostResults: readonly CleanupHostResult[];
      readonly failedHosts: readonly CleanupHostFailure[];
    }
  | {
      readonly status: "cancelled";
      readonly archivedCount: number;
      readonly hostResults: readonly CleanupHostResult[];
      readonly failedHosts: readonly CleanupHostFailure[];
    }
  | {
      readonly status: "completed";
      readonly archivedCount: number;
      readonly hostResults: readonly CleanupHostResult[];
      readonly failedHosts: readonly CleanupHostFailure[];
    };

export function collectRetentionCandidatesFromHostState(
  state: AppState,
): RetentionThreadCandidate[] {
  const orderedIds: ThreadId[] = [];
  const seen = new Set<ThreadId>();
  const addId = (id: ThreadId) => {
    if (seen.has(id)) return;
    seen.add(id);
    orderedIds.push(id);
  };

  for (const id of state.threadIds ?? []) addId(id);
  for (const id of Object.keys(state.threadShellById ?? {}) as ThreadId[]) addId(id);
  for (const id of Object.keys(state.sidebarThreadSummaryById ?? {}) as ThreadId[]) addId(id);

  const candidates: RetentionThreadCandidate[] = [];
  for (const id of orderedIds) {
    const shell = state.threadShellById?.[id];
    const summary = state.sidebarThreadSummaryById?.[id];
    const createdAt = shell?.createdAt ?? summary?.createdAt;
    if (!createdAt) continue;

    const session = state.threadSessionById?.[id] ?? summary?.session ?? null;
    const latestTurn = state.threadTurnStateById?.[id]?.latestTurn ?? summary?.latestTurn ?? null;

    candidates.push({
      id,
      createdAt,
      updatedAt: shell?.updatedAt ?? summary?.updatedAt ?? null,
      latestUserMessageAt: shell?.latestUserMessageAt ?? summary?.latestUserMessageAt ?? null,
      archivedAt: shell?.archivedAt ?? summary?.archivedAt ?? null,
      isPinned: shell?.isPinned === true || summary?.isPinned === true,
      snoozedUntil: shell?.snoozedUntil ?? summary?.snoozedUntil ?? null,
      parentThreadId: shell?.parentThreadId ?? summary?.parentThreadId ?? null,
      hasPendingApprovals: summary?.hasPendingApprovals === true,
      hasPendingUserInput: summary?.hasPendingUserInput === true,
      hasLiveTailWork: summary?.hasLiveTailWork === true,
      latestTurn,
      session,
    });
  }
  return candidates;
}

export function pinnedThreadIdsForHost(
  pinnedScopedIds: readonly ScopedThreadId[],
  hostId: HostId,
): ReadonlySet<ThreadId> {
  const result = new Set<ThreadId>();
  for (const scopedId of pinnedScopedIds) {
    const ref = unscopeThread(scopedId);
    if (ref.hostId === hostId) {
      result.add(ref.threadId);
    }
  }
  return result;
}

export function summarizeCleanupCandidates(input: {
  readonly hosts: ReadonlyArray<{ readonly hostId: HostId; readonly state: AppState | undefined }>;
  readonly pinnedScopedIds?: readonly ScopedThreadId[];
  readonly nowMs?: number;
}): CleanupCandidatesSummary {
  const nowMs = input.nowMs ?? Date.now();
  const pinnedScopedIds = input.pinnedScopedIds ?? [];
  let localCount = 0;
  let remoteCount = 0;
  const byHost: Array<{
    readonly hostId: HostId;
    readonly isRemote: boolean;
    readonly count: number;
  }> = [];

  for (const host of input.hosts) {
    if (!host.state) continue;
    const protectedIds = pinnedThreadIdsForHost(pinnedScopedIds, host.hostId);
    const count = getRetentionArchiveRootIds(
      collectRetentionCandidatesFromHostState(host.state),
      nowMs,
      protectedIds,
    ).length;
    const isRemote = host.hostId !== LOCAL_HOST_ID;
    if (isRemote) remoteCount += count;
    else localCount += count;
    if (count > 0) {
      byHost.push({ hostId: host.hostId, isRemote, count });
    }
  }

  return {
    totalCount: localCount + remoteCount,
    localCount,
    remoteCount,
    byHost,
  };
}

export function formatCleanupStatusSummary(summary: CleanupCandidatesSummary): string {
  if (summary.totalCount === 0) {
    return `No inactive threads older than ${THREAD_RETENTION_UNUSED_DAYS} days.`;
  }
  const base = `${summary.totalCount} ${pluralize(summary.totalCount, "thread")} older than ${THREAD_RETENTION_UNUSED_DAYS} days ready to archive`;
  if (summary.localCount > 0 && summary.remoteCount > 0) {
    return `${base} (${summary.localCount} Local · ${summary.remoteCount} Remote).`;
  }
  if (summary.remoteCount > 0) {
    return `${base} (Remote).`;
  }
  return `${base} (Local).`;
}

async function resolveProtectedThreadIds(
  host: CleanupHostTarget,
  pinnedScopedIds: readonly ScopedThreadId[],
): Promise<ReadonlySet<ThreadId>> {
  const protectedIds = new Set<ThreadId>(pinnedThreadIdsForHost(pinnedScopedIds, host.hostId));
  if (!host.api?.automation || typeof host.api.automation.list !== "function") {
    return protectedIds;
  }
  try {
    const result = await host.api.automation.list({ includeArchived: false });
    for (const definition of result.definitions ?? []) {
      const continuationThreadId = automationContinuationThreadId(definition);
      if (definition.enabled && continuationThreadId !== null) {
        protectedIds.add(continuationThreadId);
      }
    }
  } catch {
    // Older remote servers or restricted setups may not expose automation.list;
    // keep pinned protection intact and continue rather than blocking manual cleanup.
  }
  return protectedIds;
}

function formatErrorMessage(error: unknown): string {
  return error instanceof Error && error.message.length > 0 ? error.message : String(error);
}

export async function cleanUpInactiveThreadsAcrossHosts(input: {
  readonly hosts: readonly CleanupHostTarget[];
  readonly pinnedScopedIds?: readonly ScopedThreadId[];
  readonly nowMs?: number;
  readonly confirmDialog: (message: string) => Promise<boolean>;
}): Promise<CleanupInactiveThreadsResult> {
  const nowMs = input.nowMs ?? Date.now();
  const pinnedScopedIds = input.pinnedScopedIds ?? [];
  const failedHosts: CleanupHostFailure[] = [];
  const plans: Array<{
    readonly host: CleanupHostTarget;
    readonly threadIds: readonly ThreadId[];
  }> = [];

  for (const host of input.hosts) {
    if (!host.api) continue;
    let candidates: readonly RetentionThreadCandidate[];
    if (typeof host.api.orchestration.getShellSnapshot === "function") {
      try {
        const snapshot = await host.api.orchestration.getShellSnapshot();
        candidates = snapshot.threads;
      } catch (error) {
        failedHosts.push({
          hostId: host.hostId,
          hostLabel: host.label,
          error: formatErrorMessage(error),
        });
        continue;
      }
    } else if (host.fallbackState) {
      candidates = collectRetentionCandidatesFromHostState(host.fallbackState);
    } else {
      continue;
    }

    const protectedIds = await resolveProtectedThreadIds(host, pinnedScopedIds);
    const threadIds = getRetentionArchiveRootIds(candidates, nowMs, protectedIds);
    if (threadIds.length > 0) {
      plans.push({ host, threadIds });
    }
  }

  const totalEligible = plans.reduce((sum, plan) => sum + plan.threadIds.length, 0);
  if (totalEligible === 0) {
    return {
      status: "nothing-to-clean",
      archivedCount: 0,
      hostResults: [],
      failedHosts,
    };
  }

  const breakdownLines = plans.map((plan) => {
    const scopeLabel = plan.host.isRemote ? `Remote (${plan.host.label})` : "Local";
    return `• ${scopeLabel}: ${plan.threadIds.length} ${pluralize(plan.threadIds.length, "thread")}`;
  });
  const confirmMessage = [
    `Archive ${totalEligible} inactive ${pluralize(totalEligible, "thread")} older than ${THREAD_RETENTION_UNUSED_DAYS} days?`,
    "",
    ...breakdownLines,
    "",
    "Pinned, snoozed, active, and automation-linked threads are kept. Archived threads can be restored anytime from Settings → Archived.",
  ].join("\n");

  const confirmed = await input.confirmDialog(confirmMessage);
  if (!confirmed) {
    return {
      status: "cancelled",
      archivedCount: 0,
      hostResults: [],
      failedHosts,
    };
  }

  let archivedCount = 0;
  const hostResults: CleanupHostResult[] = [];
  for (const plan of plans) {
    if (!plan.host.api) continue;
    let hostArchived = 0;
    let hostFailed = 0;
    let firstError: string | null = null;
    for (const threadId of plan.threadIds) {
      try {
        await archiveThreadFromClient(plan.host.api.orchestration, threadId);
        hostArchived += 1;
        archivedCount += 1;
      } catch (error) {
        hostFailed += 1;
        firstError ??= formatErrorMessage(error);
      }
    }
    hostResults.push({
      hostId: plan.host.hostId,
      hostLabel: plan.host.label,
      isRemote: plan.host.isRemote,
      archivedCount: hostArchived,
      failedCount: hostFailed,
    });
    if (hostFailed > 0 && firstError !== null) {
      failedHosts.push({
        hostId: plan.host.hostId,
        hostLabel: plan.host.label,
        error: `${hostFailed} ${pluralize(hostFailed, "thread")} failed: ${firstError}`,
      });
    }
  }

  return {
    status: "completed",
    archivedCount,
    hostResults,
    failedHosts,
  };
}
