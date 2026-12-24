// FILE: useThreadPullRequests.ts
// Purpose: Shared PR-badge source for thread rows (sidebar tree, activity view, kanban
//          cards). Polls live git status per checkout plus the stored PR reference per
//          thread, then resolves which PR each thread row should surface.
// Layer: UI state hook (resolution rules live in Sidebar.logic.ts)
// Exports: useThreadPullRequests, resolveThreadPullRequestFallback, toThreadPullRequest

import type {
  GitStatusResult,
  OrchestrationThreadPullRequest,
  ProjectId,
  ThreadId,
} from "@saint/contracts";
import { resolveThreadWorkspaceCwd } from "@saint/shared/threadEnvironment";
import { useQueries } from "@tanstack/react-query";
import { useMemo, useRef } from "react";

import { resolveSidebarThreadPullRequest } from "../components/Sidebar.logic";
import { useHostId } from "../hosts/hostScope";
import { gitResolvePullRequestQueryOptions, gitStatusQueryOptions } from "../lib/gitReactQuery";
import type { SidebarThreadSummary } from "../types";

export type ThreadPullRequest = GitStatusResult["pr"];

export type ThreadPullRequestSource = Pick<
  SidebarThreadSummary,
  "id" | "projectId" | "branch" | "envMode" | "worktreePath" | "lastKnownPr"
>;

const THREAD_PR_STALE_TIME_MS = 30_000;
// Every visible row costs one GitHub API call per tick, so badges poll at the relaxed git-status
// cadence. Local pushes, merges, and turn activity still refresh them through git invalidation.
const THREAD_PR_REFETCH_INTERVAL_MS = 300_000;
const EMPTY_THREAD_PULL_REQUEST_MAP: ReadonlyMap<ThreadId, ThreadPullRequest> = new Map();

export interface UniqueStoredPrQueryTarget {
  readonly key: string;
  readonly cwd: string;
  readonly url: string;
}

function storedPrLookupKey(cwd: string, url: string): string {
  return `${cwd}\0${url}`;
}

/**
 * Deduplicates stored-PR lookup queries by `(cwd, url)` and skips live PR resolution for
 * already-merged PRs when `requireLiveStatus` is off (merged PRs are terminal).
 */
export function collectUniqueStoredPrQueryTargets(
  targets: readonly {
    readonly cwd: string | null;
    readonly lastKnownPr: OrchestrationThreadPullRequest | null;
  }[],
  requireLiveStatus: boolean | undefined,
): UniqueStoredPrQueryTarget[] {
  const seenKeys = new Set<string>();
  const uniqueTargets: UniqueStoredPrQueryTarget[] = [];
  for (const target of targets) {
    if (target.cwd === null || target.lastKnownPr === null) {
      continue;
    }
    const url = target.lastKnownPr.url.trim();
    if (url.length === 0) {
      continue;
    }
    if (!requireLiveStatus && target.lastKnownPr.state === "merged") {
      continue;
    }
    const key = storedPrLookupKey(target.cwd, url);
    if (seenKeys.has(key)) {
      continue;
    }
    seenKeys.add(key);
    uniqueTargets.push({ key, cwd: target.cwd, url });
  }
  return uniqueTargets;
}

function threadPullRequestsEqual(left: ThreadPullRequest, right: ThreadPullRequest): boolean {
  if (left === right) {
    return true;
  }
  if (left === null || right === null) {
    return false;
  }
  return (
    left.number === right.number &&
    left.title === right.title &&
    left.url === right.url &&
    left.baseBranch === right.baseBranch &&
    left.headBranch === right.headBranch &&
    left.state === right.state &&
    left.isDraft === right.isDraft &&
    left.mergeability === right.mergeability &&
    left.additions === right.additions &&
    left.deletions === right.deletions &&
    left.changedFiles === right.changedFiles
  );
}

/**
 * Reuses the previous `Map` reference when every thread resolves to the exact same PR value,
 * and reuses per-thread PR object references for unchanged rows so memoized rows skip re-renders.
 */
export function stabilizeThreadPullRequestMap(
  previous: ReadonlyMap<ThreadId, ThreadPullRequest>,
  next: Map<ThreadId, ThreadPullRequest>,
): ReadonlyMap<ThreadId, ThreadPullRequest> {
  if (next.size === 0) {
    return previous.size === 0 ? previous : EMPTY_THREAD_PULL_REQUEST_MAP;
  }
  let allEqual = previous.size === next.size;
  for (const [threadId, nextPr] of next) {
    if (!previous.has(threadId)) {
      allEqual = false;
      continue;
    }
    const previousPr = previous.get(threadId) ?? null;
    if (threadPullRequestsEqual(previousPr, nextPr)) {
      if (previousPr !== nextPr) {
        next.set(threadId, previousPr);
      }
    } else {
      allEqual = false;
    }
  }
  return allEqual ? previous : next;
}

// Also accepts persisted `lastKnownPr` entries, whose draft/mergeability/diff fields are
// optional because older rows predate them.
export function toThreadPullRequest(
  pr:
    | NonNullable<ThreadPullRequest>
    | {
        number: number;
        title: string;
        url: string;
        baseBranch: string;
        headBranch: string;
        state: "open" | "closed" | "merged";
        isDraft?: boolean | undefined;
        mergeability?: "mergeable" | "conflicting" | "unknown" | undefined;
        additions?: number | null | undefined;
        deletions?: number | null | undefined;
        changedFiles?: number | null | undefined;
      },
): ThreadPullRequest {
  return {
    number: pr.number,
    title: pr.title,
    url: pr.url,
    baseBranch: pr.baseBranch,
    headBranch: pr.headBranch,
    state: pr.state,
    isDraft: pr.isDraft ?? false,
    mergeability: pr.mergeability ?? "unknown",
    additions: pr.additions ?? null,
    deletions: pr.deletions ?? null,
    changedFiles: pr.changedFiles ?? null,
  };
}

/**
 * Resolution for a thread row without live git-status coverage: rows revealed before the
 * shared hook picks them up (activity paging reveals a row a paint earlier) or rendered
 * where no checkout is resolvable. Runs the same persisted-PR validation as the live
 * path, so a stale "open" badge the resolver already ruled out cannot reappear here.
 */
export function resolveThreadPullRequestFallback(input: {
  readonly branch: string | null;
  readonly hasDedicatedWorktree: boolean;
  readonly lastKnownPr: OrchestrationThreadPullRequest | null | undefined;
}): ThreadPullRequest {
  return resolveSidebarThreadPullRequest({
    threadBranch: input.branch,
    liveBranch: null,
    hasLiveStatus: false,
    hasDedicatedWorktree: input.hasDedicatedWorktree,
    livePullRequest: null,
    persistedPullRequest: input.lastKnownPr ? toThreadPullRequest(input.lastKnownPr) : null,
  });
}

/**
 * Resolves the PR badge for each given thread. Callers pass only the rows they render:
 * every distinct thread-owned worktree gets a polled git-status query and every stored PR
 * reference a polled lookup. Shared local checkouts intentionally use only the durable thread PR:
 * their live branch may belong to another concurrent thread.
 */
export function useThreadPullRequests(input: {
  readonly threads: readonly ThreadPullRequestSource[];
  readonly projectCwdById: ReadonlyMap<ProjectId, string>;
  /**
   * When true, a thread only enters the map once its live git-status query has
   * resolved — no persisted `lastKnownPr` fallback. For claims that must be
   * live-confirmed (e.g. the needs-review filter); badge rendering keeps the
   * default persisted fallback.
   */
  readonly requireLiveStatus?: boolean;
}): ReadonlyMap<ThreadId, ThreadPullRequest> {
  const { threads, projectCwdById, requireLiveStatus } = input;
  const hostId = useHostId();
  const threadGitTargets = useMemo(
    () =>
      threads.map((thread) => ({
        threadId: thread.id,
        branch: thread.branch,
        lastKnownPr: thread.lastKnownPr ?? null,
        hasDedicatedWorktree: thread.worktreePath !== null,
        cwd: resolveThreadWorkspaceCwd({
          projectCwd: projectCwdById.get(thread.projectId) ?? null,
          envMode: thread.envMode,
          worktreePath: thread.worktreePath,
        }),
      })),
    [projectCwdById, threads],
  );
  const threadGitStatusCwds = useMemo(
    () => [
      ...new Set(
        threadGitTargets
          .filter((target) => target.hasDedicatedWorktree)
          .map((target) => target.cwd)
          .filter((cwd): cwd is string => cwd !== null),
      ),
    ],
    [threadGitTargets],
  );
  const threadGitStatusQueries = useQueries({
    queries: threadGitStatusCwds.map((cwd) => ({
      ...gitStatusQueryOptions(cwd, true, hostId),
      staleTime: THREAD_PR_STALE_TIME_MS,
      refetchInterval: THREAD_PR_REFETCH_INTERVAL_MS,
      ...(requireLiveStatus ? {} : { refetchOnWindowFocus: false, refetchOnReconnect: false }),
    })),
  });
  const uniqueStoredPrTargets = useMemo(
    () => collectUniqueStoredPrQueryTargets(threadGitTargets, requireLiveStatus),
    [requireLiveStatus, threadGitTargets],
  );
  const threadStoredPrQueries = useQueries({
    queries: uniqueStoredPrTargets.map((target) => ({
      ...gitResolvePullRequestQueryOptions({
        cwd: target.cwd,
        reference: target.url,
        pollIntervalMs: THREAD_PR_REFETCH_INTERVAL_MS,
        hostId,
      }),
      staleTime: THREAD_PR_STALE_TIME_MS,
      ...(requireLiveStatus ? {} : { refetchOnWindowFocus: false, refetchOnReconnect: false }),
    })),
  });
  const computedMap = useMemo(() => {
    const statusByCwd = new Map<string, GitStatusResult>();
    for (let index = 0; index < threadGitStatusCwds.length; index += 1) {
      const cwd = threadGitStatusCwds[index];
      if (!cwd) continue;
      // Keep the last successful snapshot during a failed background refetch. React Query
      // retains that data, and it is still a better branch authority than stale thread metadata.
      const status = threadGitStatusQueries[index]?.data;
      if (status) {
        statusByCwd.set(cwd, status);
      }
    }

    const liveResolvedStoredPrByKey = new Map<string, ThreadPullRequest>();
    for (let index = 0; index < uniqueStoredPrTargets.length; index += 1) {
      const target = uniqueStoredPrTargets[index];
      if (!target) {
        continue;
      }
      const result = threadStoredPrQueries[index]?.data?.pullRequest ?? null;
      if (result) {
        liveResolvedStoredPrByKey.set(target.key, toThreadPullRequest(result));
      }
    }

    const map = new Map<ThreadId, ThreadPullRequest>();
    for (const target of threadGitTargets) {
      const status = target.cwd ? statusByCwd.get(target.cwd) : undefined;
      if (requireLiveStatus && status === undefined) {
        continue;
      }
      const lookupUrl = target.lastKnownPr?.url.trim() ?? "";
      const liveResolvedStoredPr =
        target.cwd !== null && lookupUrl.length > 0
          ? (liveResolvedStoredPrByKey.get(storedPrLookupKey(target.cwd, lookupUrl)) ?? null)
          : null;
      // requireLiveStatus also narrows the persisted channel to PRs the
      // resolve-query actually re-fetched — a raw lastKnownPr is not live
      // confirmation either.
      const persistedPr = requireLiveStatus
        ? liveResolvedStoredPr
        : (liveResolvedStoredPr ??
          (target.lastKnownPr ? toThreadPullRequest(target.lastKnownPr) : null));
      map.set(
        target.threadId,
        resolveSidebarThreadPullRequest({
          threadBranch: target.branch,
          liveBranch: status?.branch ?? null,
          hasLiveStatus: status !== undefined,
          hasDedicatedWorktree: target.hasDedicatedWorktree,
          livePullRequest: status?.pr ?? null,
          persistedPullRequest: persistedPr,
        }),
      );
    }
    return map;
  }, [
    requireLiveStatus,
    threadGitStatusCwds,
    threadGitStatusQueries,
    threadGitTargets,
    threadStoredPrQueries,
    uniqueStoredPrTargets,
  ]);
  const previousMapRef = useRef<ReadonlyMap<ThreadId, ThreadPullRequest>>(
    EMPTY_THREAD_PULL_REQUEST_MAP,
  );
  const stabilizedMap = stabilizeThreadPullRequestMap(previousMapRef.current, computedMap);
  previousMapRef.current = stabilizedMap;
  return stabilizedMap;
}
