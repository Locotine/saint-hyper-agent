// FILE: threadRetention.ts
// Purpose: Shared 7-day inactive thread selection rules used by server background retention
//          and client-triggered thread cleanup across local and remote hosts.
// Layer: Shared retention policy
// Exports: THREAD_RETENTION_UNUSED_DAYS, THREAD_RETENTION_UNUSED_MS,
//          getThreadLastActivityMs, isRetentionThreadBusy, getRetentionArchiveRootIds

import type { ThreadId } from "@saint/contracts";

export const THREAD_RETENTION_UNUSED_DAYS = 7;
export const THREAD_RETENTION_UNUSED_MS = THREAD_RETENTION_UNUSED_DAYS * 24 * 60 * 60 * 1000;

export interface RetentionThreadCandidate {
  readonly id: ThreadId;
  readonly createdAt: string;
  readonly updatedAt?: string | null | undefined;
  readonly latestUserMessageAt?: string | null | undefined;
  readonly archivedAt?: string | null | undefined;
  readonly deletedAt?: string | null | undefined;
  readonly isPinned?: boolean | undefined;
  readonly snoozedUntil?: string | null | undefined;
  readonly parentThreadId?: ThreadId | null | undefined;
  readonly hasPendingApprovals?: boolean | undefined;
  readonly hasPendingUserInput?: boolean | undefined;
  readonly hasLiveTailWork?: boolean | undefined;
  readonly latestTurn?: { readonly state: string } | null | undefined;
  readonly session?:
    | {
        readonly status?: string | null | undefined;
        readonly orchestrationStatus?: string | null | undefined;
        readonly activeTurnId?: string | null | undefined;
      }
    | null
    | undefined;
}

function parseIsoMs(value: string | null | undefined): number | null {
  if (!value) return null;
  const ms = Date.parse(value);
  return Number.isFinite(ms) ? ms : null;
}

// Never trust a single timestamp: forked/handoff threads inherit the source
// conversation's message timestamps, so `latestUserMessageAt` can predate the
// thread's own creation. The newest signal wins so a thread is only swept when
// every timestamp we have is past the cutoff.
export function getThreadLastActivityMs(thread: RetentionThreadCandidate): number | null {
  let lastActivityMs: number | null = null;
  for (const value of [thread.latestUserMessageAt, thread.updatedAt, thread.createdAt]) {
    const ms = parseIsoMs(value);
    if (ms === null) continue;
    if (lastActivityMs === null || ms > lastActivityMs) {
      lastActivityMs = ms;
    }
  }
  return lastActivityMs;
}

function isThreadArchived(thread: RetentionThreadCandidate): boolean {
  return (thread.archivedAt ?? null) !== null;
}

function isThreadDeleted(thread: RetentionThreadCandidate): boolean {
  return (thread.deletedAt ?? null) !== null;
}

export function isRetentionThreadBusy(thread: RetentionThreadCandidate): boolean {
  if (
    thread.session?.status === "starting" ||
    thread.session?.status === "running" ||
    thread.session?.status === "connecting"
  ) {
    return true;
  }
  if (
    thread.session?.orchestrationStatus === "starting" ||
    thread.session?.orchestrationStatus === "running"
  ) {
    return true;
  }
  if (thread.session?.activeTurnId !== null && thread.session?.activeTurnId !== undefined) {
    return true;
  }
  if (thread.latestTurn?.state === "running") {
    return true;
  }
  if (
    thread.hasPendingApprovals === true ||
    thread.hasPendingUserInput === true ||
    thread.hasLiveTailWork === true
  ) {
    return true;
  }
  return false;
}

function isThreadEligibleForRetention(
  thread: RetentionThreadCandidate,
  cutoffMs: number,
  protectedThreadIds: ReadonlySet<ThreadId>,
): boolean {
  if (protectedThreadIds.has(thread.id)) return false;
  if (thread.isPinned === true) return false;
  // Archiving clears a pending snooze, so its reminder would never fire.
  if ((thread.snoozedUntil ?? null) !== null) return false;
  if (isRetentionThreadBusy(thread)) return false;
  const lastActivityMs = getThreadLastActivityMs(thread);
  return lastActivityMs !== null && lastActivityMs <= cutoffMs;
}

// Archiving a parent also archives its active subagent subtree. Select only roots
// whose entire subtree is eligible, then omit eligible descendants that the root
// command will archive. This prevents retention from cascading over a protected,
// pinned, snoozed, busy, or recent child and avoids duplicate archive commands.
export function getRetentionArchiveRootIds(
  threads: Iterable<RetentionThreadCandidate>,
  nowMs = Date.now(),
  protectedThreadIds: ReadonlySet<ThreadId> = new Set(),
  maxAgeMs = THREAD_RETENTION_UNUSED_MS,
): ThreadId[] {
  const cutoffMs = nowMs - maxAgeMs;
  const activeThreads = new Map<ThreadId, RetentionThreadCandidate>();

  for (const thread of threads) {
    if (isThreadDeleted(thread) || isThreadArchived(thread)) continue;
    activeThreads.set(thread.id, thread);
  }

  const eligibleThreadIds = new Set<ThreadId>();
  const childIdsByParentId = new Map<ThreadId, ThreadId[]>();
  for (const thread of activeThreads.values()) {
    if (isThreadEligibleForRetention(thread, cutoffMs, protectedThreadIds)) {
      eligibleThreadIds.add(thread.id);
    }
    const parentThreadId = thread.parentThreadId ?? null;
    if (parentThreadId === null || !activeThreads.has(parentThreadId)) continue;
    const childIds = childIdsByParentId.get(parentThreadId) ?? [];
    childIds.push(thread.id);
    childIdsByParentId.set(parentThreadId, childIds);
  }

  const archiveableSubtreeByThreadId = new Map<ThreadId, boolean>();
  const visitingThreadIds = new Set<ThreadId>();
  const canArchiveSubtree = (threadId: ThreadId): boolean => {
    const cached = archiveableSubtreeByThreadId.get(threadId);
    if (cached !== undefined) return cached;
    if (!eligibleThreadIds.has(threadId) || visitingThreadIds.has(threadId)) {
      return false;
    }
    visitingThreadIds.add(threadId);
    const canArchive = (childIdsByParentId.get(threadId) ?? []).every(canArchiveSubtree);
    visitingThreadIds.delete(threadId);
    archiveableSubtreeByThreadId.set(threadId, canArchive);
    return canArchive;
  };

  return [...activeThreads.values()]
    .filter((thread) => {
      const parentThreadId = thread.parentThreadId ?? null;
      const isActiveSubtreeRoot = parentThreadId === null || !activeThreads.has(parentThreadId);
      return isActiveSubtreeRoot && canArchiveSubtree(thread.id);
    })
    .map((thread) => thread.id);
}
