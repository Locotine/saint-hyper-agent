import { DEFAULT_GIT_RECENT_COMMIT_LIMIT } from "@saint/contracts";
import type {
  GitHandoffThreadInput,
  GitReadWorkingTreeDiffInput,
  GitRemoveWorktreeInput,
  GitStackedAction,
  ModelSelection,
  NativeApi,
  ProviderStartOptions,
} from "@saint/contracts";
import { LOCAL_HOST_ID, parseHostId, type HostId } from "@saint/shared/hostId";
import { mutationOptions, queryOptions, type QueryClient } from "@tanstack/react-query";
import { apiFor } from "../hosts/hostApi";
import { ensureLocalNativeApi } from "../nativeApi";
import { createActivityRefreshThrottle } from "./activityRefreshThrottle";
import { EXPENSIVE_READ_RETRY_OPTIONS, isRpcCapacityExceededError } from "./expensiveReadRetry";
import { preserveActivePullRequestActionGitFields } from "./pullRequestGitCache";
import { capturePullRequestActionReadFence } from "./pullRequestMutationCoordinator";

const GIT_STATUS_STALE_TIME_MS = 30_000;
// Freshness is driven primarily by event-based invalidation (turn lifecycle +
// file-change domain events in __root.tsx) plus refetchOnWindowFocus/reconnect.
// The periodic timers are only a safety net for out-of-band edits while the tab
// stays focused, so they run at a relaxed cadence instead of every minute.
const GIT_STATUS_REFETCH_INTERVAL_MS = 300_000;
const GIT_BRANCHES_STALE_TIME_MS = 15_000;
const GIT_BRANCHES_REFETCH_INTERVAL_MS = 300_000;
const GIT_WORKING_TREE_DIFF_STALE_TIME_MS = 5_000;
const GIT_BLAME_LINE_STALE_TIME_MS = 30_000;
export const GIT_WORKING_TREE_DIFF_LIVE_REFETCH_INTERVAL_MS = 4_000;

export function isGitExpensiveReadCapacityError(
  error: unknown,
): error is { readonly code: string; readonly retryAfterMs?: unknown } {
  return isRpcCapacityExceededError(error);
}

const GIT_EXPENSIVE_READ_RETRY_OPTIONS = EXPENSIVE_READ_RETRY_OPTIONS;

export const gitQueryKeys = {
  all: ["git"] as const,
  statuses: ["git", "status"] as const,
  pullRequests: ["git", "pull-request"] as const,
  githubRepository: (cwd: string | null) => ["git", "github-repository", cwd] as const,
  status: (cwd: string | null) => ["git", "status", cwd] as const,
  branches: (cwd: string | null) => ["git", "branches", cwd] as const,
  recentCommits: (cwd: string | null, limit: number) =>
    ["git", "recent-commits", cwd, limit] as const,
  pullRequest: (cwd: string | null) => ["git", "pull-request", cwd] as const,
  workingTreeDiffs: (cwd: string | null) => ["git", "working-tree-diff", cwd] as const,
  workingTreeDiff: (
    cwd: string | null,
    scope: GitReadWorkingTreeDiffInput["scope"] = "workingTree",
    compareRef: string | null = null,
    filePath: string | null = null,
  ) =>
    filePath === null
      ? (["git", "working-tree-diff", cwd, scope, compareRef] as const)
      : (["git", "working-tree-diff", cwd, scope, compareRef, "file", filePath] as const),
  // Deliberately nested under the patch key so every existing
  // `["git", "working-tree-diff", ...]` invalidation refreshes the counts too.
  workingTreeDiffStats: (
    cwd: string | null,
    scope: GitReadWorkingTreeDiffInput["scope"] = "workingTree",
    compareRef: string | null = null,
  ) => ["git", "working-tree-diff", cwd, scope, compareRef, "stats"] as const,
  blameLine: (
    cwd: string | null,
    filePath: string | null,
    line: number | null,
    rev: string | null,
    base: "branch" | null,
  ) => ["git", "blame-line", cwd, filePath, line, rev, base] as const,
  fileAtRev: (
    cwd: string | null,
    filePath: string | null,
    rev: string | null,
    base: "branch" | "index" | null,
  ) => ["git", "file-at-rev", cwd, filePath, rev, base] as const,
  diffSummary: (
    cacheScope: string | null,
    model: string | null,
    modelSelectionKey: string | null,
    codexHomePath: string | null,
    providerOptionsKey: string | null,
    patchKey: string | null,
  ) =>
    [
      "git",
      "diff-summary",
      cacheScope,
      model,
      modelSelectionKey,
      codexHomePath,
      providerOptionsKey,
      patchKey,
    ] as const,
};

export const gitMutationKeys = {
  init: (cwd: string | null) => ["git", "mutation", "init", cwd] as const,
  checkout: (cwd: string | null) => ["git", "mutation", "checkout", cwd] as const,
  runStackedAction: (cwd: string | null) => ["git", "mutation", "run-stacked-action", cwd] as const,
  pull: (cwd: string | null) => ["git", "mutation", "pull", cwd] as const,
  preparePullRequestThread: (cwd: string | null) =>
    ["git", "mutation", "prepare-pull-request-thread", cwd] as const,
  handoffThread: (cwd: string | null) => ["git", "mutation", "handoff-thread", cwd] as const,
  stageFiles: (cwd: string | null) => ["git", "mutation", "stage-files", cwd] as const,
  unstageFiles: (cwd: string | null) => ["git", "mutation", "unstage-files", cwd] as const,
};

type GitRefreshDepth = "availability" | "active-details";
/**
 * "local" skips the GitHub repository and pull-request reads: agent tool activity only
 * moves the working copy, and those remote reads fan out per visible PR in the folder.
 */
type GitRefreshScope = "all" | "local";

interface ActiveGitRefresh {
  depth: GitRefreshDepth;
  /** Read when each phase starts, so a queued "local" refresh can be upgraded to "all". */
  includeRemote: boolean;
  started: boolean;
  /** Resolves after the availability phase (repository/status/branches). */
  availability: Promise<void>;
  /** Resolves after the full refresh, including active detail reads when requested. */
  promise: Promise<void>;
}

const activeGitRefreshes = new WeakMap<QueryClient, Map<string, ActiveGitRefresh>>();
const gitRefreshQueueTails = new WeakMap<QueryClient, Map<HostId | undefined, Promise<void>>>();

/** One queue per host: a slow or lost connection must not hold up Git on the other computers. */
function enqueueGitRefresh(
  queryClient: QueryClient,
  hostId: HostId | undefined,
  refresh: () => Promise<void>,
): Promise<void> {
  let tails = gitRefreshQueueTails.get(queryClient);
  if (!tails) {
    tails = new Map();
    gitRefreshQueueTails.set(queryClient, tails);
  }
  const hostTails = tails;
  const previous = hostTails.get(hostId) ?? Promise.resolve();
  const result = previous.catch(() => undefined).then(refresh);
  const settled = result.then(
    () => undefined,
    () => undefined,
  );
  hostTails.set(hostId, settled);
  void settled.then(() => {
    if (hostTails.get(hostId) === settled) hostTails.delete(hostId);
  });
  return result;
}

function gitRefreshKey(cwd: string, hostId?: HostId): string {
  return `${hostId ?? "*"}\0${cwd}`;
}

function queryKeyMatchesGitHost(queryKey: readonly unknown[], hostId: HostId | undefined): boolean {
  if (hostId === undefined) return true;
  const last = queryKey.at(-1);
  const trailingHost = typeof last === "string" ? parseHostId(last) : null;
  const queryHostId =
    trailingHost !== null && trailingHost !== LOCAL_HOST_ID ? trailingHost : LOCAL_HOST_ID;
  return queryHostId === hostId;
}

function isWorkingTreeDiffStatsKey(queryKey: readonly unknown[]): boolean {
  return queryKey.at(-1) === "stats" || queryKey.at(-2) === "stats";
}

function trackGitRefresh(
  queryClient: QueryClient,
  refreshKey: string,
  entry: ActiveGitRefresh,
): Promise<void> {
  let refreshes = activeGitRefreshes.get(queryClient);
  if (!refreshes) {
    refreshes = new Map();
    activeGitRefreshes.set(queryClient, refreshes);
  }
  refreshes.set(refreshKey, entry);
  const cleanup = () => {
    if (refreshes.get(refreshKey) === entry) refreshes.delete(refreshKey);
  };
  void entry.promise.then(cleanup, cleanup);
  return entry.promise;
}

/**
 * Refetches the matching active queries from scratch. A fetch already in flight may have
 * read the repository before whatever change triggered this refresh (e.g. a checkout or
 * pull that just settled), so reusing it would mark stale data fresh. It is cancelled
 * explicitly first because refetchQueries' cancelRefetch only cancels fetches on queries
 * that already hold data — a cold query's initial fetch would otherwise be joined.
 */
async function refetchFreshGitQueries(
  queryClient: QueryClient,
  queryKey: readonly unknown[],
): Promise<void> {
  await queryClient.cancelQueries({ queryKey, exact: true, fetchStatus: "fetching" });
  await queryClient.refetchQueries(
    { queryKey, exact: true, type: "active" },
    { cancelRefetch: true },
  );
}

async function invalidateAndRefetchGitFamily(
  queryClient: QueryClient,
  baseKey: readonly unknown[],
  hostId?: HostId,
): Promise<void> {
  if (hostId !== undefined) {
    const exactKey = [...baseKey, ...hostKeyPart(hostId)] as const;
    await queryClient.invalidateQueries({
      queryKey: exactKey,
      exact: true,
      refetchType: "none",
    });
    await refetchFreshGitQueries(queryClient, exactKey);
    return;
  }
  await queryClient.invalidateQueries({
    queryKey: baseKey,
    refetchType: "none",
  });
  const activeQueries = queryClient.getQueryCache().findAll({ queryKey: baseKey, type: "active" });
  await Promise.all(
    activeQueries.map((query) => refetchFreshGitQueries(queryClient, query.queryKey)),
  );
}

async function refreshGitAvailability(
  queryClient: QueryClient,
  cwd: string,
  includeRemote: boolean,
  hostId?: HostId,
): Promise<void> {
  await Promise.all([
    includeRemote
      ? queryClient.invalidateQueries({
          queryKey:
            hostId !== undefined
              ? ([...gitQueryKeys.githubRepository(cwd), ...hostKeyPart(hostId)] as const)
              : gitQueryKeys.githubRepository(cwd),
          ...(hostId !== undefined ? { exact: true } : {}),
          refetchType: "none",
        })
      : undefined,
    queryClient.invalidateQueries({
      queryKey:
        hostId !== undefined
          ? ([...gitQueryKeys.status(cwd), ...hostKeyPart(hostId)] as const)
          : gitQueryKeys.status(cwd),
      ...(hostId !== undefined ? { exact: true } : {}),
      refetchType: "none",
    }),
    queryClient.invalidateQueries({
      queryKey:
        hostId !== undefined
          ? ([...gitQueryKeys.branches(cwd), ...hostKeyPart(hostId)] as const)
          : gitQueryKeys.branches(cwd),
      ...(hostId !== undefined ? { exact: true } : {}),
      refetchType: "none",
    }),
    queryClient.invalidateQueries({
      queryKey: ["git", "recent-commits", cwd] as const,
      predicate: (query) => queryKeyMatchesGitHost(query.queryKey, hostId),
      refetchType: "none",
    }),
  ]);
  await Promise.all([
    includeRemote
      ? invalidateAndRefetchGitFamily(queryClient, gitQueryKeys.githubRepository(cwd), hostId)
      : undefined,
    invalidateAndRefetchGitFamily(queryClient, gitQueryKeys.status(cwd), hostId),
    invalidateAndRefetchGitFamily(queryClient, gitQueryKeys.branches(cwd), hostId),
    ...queryClient
      .getQueryCache()
      .findAll({
        queryKey: ["git", "recent-commits", cwd] as const,
        type: "active",
        predicate: (query) => queryKeyMatchesGitHost(query.queryKey, hostId),
      })
      .map((query) => refetchFreshGitQueries(queryClient, query.queryKey)),
  ]);
}

function activeGitDetailQueries(
  queryClient: QueryClient,
  cwd: string,
  includeRemote = true,
  hostId?: HostId,
) {
  const queryCache = queryClient.getQueryCache();
  const hostPredicate = (query: { readonly queryKey: readonly unknown[] }) =>
    queryKeyMatchesGitHost(query.queryKey, hostId);
  const queries = [
    ...queryCache.findAll({
      queryKey: gitQueryKeys.workingTreeDiffs(cwd),
      type: "active",
      predicate: hostPredicate,
    }),
    ...(includeRemote
      ? queryCache.findAll({ queryKey: gitQueryKeys.pullRequest(cwd), type: "active" })
      : []),
    // A mounted diff editor keeps showing a base blob, and an open blame
    // popover its attribution, until refetched.
    ...queryCache.findAll({
      queryKey: ["git", "file-at-rev", cwd] as const,
      type: "active",
      predicate: hostPredicate,
    }),
    ...queryCache.findAll({
      queryKey: ["git", "blame-line", cwd] as const,
      type: "active",
      predicate: hostPredicate,
    }),
  ];
  const uniqueQueries = [...new Map(queries.map((query) => [query.queryHash, query])).values()];
  return uniqueQueries.toSorted((left, right) => {
    const leftIsStats = isWorkingTreeDiffStatsKey(left.queryKey);
    const rightIsStats = isWorkingTreeDiffStatsKey(right.queryKey);
    if (leftIsStats !== rightIsStats) return leftIsStats ? -1 : 1;
    const leftIsPatch = left.queryKey[1] === "working-tree-diff" && !leftIsStats;
    const rightIsPatch = right.queryKey[1] === "working-tree-diff" && !rightIsStats;
    if (leftIsPatch !== rightIsPatch) return leftIsPatch ? 1 : -1;
    return left.queryHash.localeCompare(right.queryHash);
  });
}

async function refreshActiveGitDetails(
  queryClient: QueryClient,
  cwd: string,
  includeRemote: boolean,
  hostId?: HostId,
): Promise<void> {
  const hostPredicate = (query: { readonly queryKey: readonly unknown[] }) =>
    queryKeyMatchesGitHost(query.queryKey, hostId);
  await Promise.all([
    queryClient.invalidateQueries({
      queryKey: gitQueryKeys.workingTreeDiffs(cwd),
      predicate: hostPredicate,
      refetchType: "none",
    }),
    includeRemote
      ? queryClient.invalidateQueries({
          queryKey: gitQueryKeys.pullRequest(cwd),
          refetchType: "none",
        })
      : undefined,
    // Revision-dependent families: after a save, commit, or branch movement the
    // cached attribution/blobs would otherwise survive their stale windows.
    queryClient.invalidateQueries({
      queryKey: ["git", "blame-line", cwd] as const,
      predicate: hostPredicate,
      refetchType: "none",
    }),
    queryClient.invalidateQueries({
      queryKey: ["git", "file-at-rev", cwd] as const,
      predicate: hostPredicate,
      refetchType: "none",
    }),
  ]);
  for (const query of activeGitDetailQueries(queryClient, cwd, includeRemote, hostId)) {
    await enqueueGitRefresh(queryClient, hostId, () =>
      refetchFreshGitQueries(queryClient, query.queryKey),
    );
  }
}

/**
 * Revalidates active working-tree diff variants from scratch after a watched
 * file changes. Reads stay on the shared Git queue so stats and patch variants
 * do not run in parallel.
 */
export async function refreshGitWorkingTreeDiffsForCwd(
  queryClient: QueryClient,
  cwd: string,
  hostId?: HostId,
): Promise<void> {
  await queryClient.invalidateQueries({
    queryKey: gitQueryKeys.workingTreeDiffs(cwd),
    predicate: (query) => queryKeyMatchesGitHost(query.queryKey, hostId),
    refetchType: "none",
  });
  const queries = activeGitDetailQueries(queryClient, cwd, true, hostId).filter(
    (query) => query.queryKey[1] === "working-tree-diff",
  );
  for (const query of queries) {
    await enqueueGitRefresh(queryClient, hostId, () =>
      refetchFreshGitQueries(queryClient, query.queryKey),
    );
  }
}

const activeFileWriteRefreshes = new WeakMap<
  QueryClient,
  Map<string, { generation: number; promise: Promise<void> }>
>();

/** Refresh only working-copy data after file writes. Autosave must not refetch
 * PRs, branches or revision blobs for each pause in typing. Watcher echoes join
 * the pending refresh; events arriving during a read request one fresh pass. */
export function refreshGitAfterFileWrite(
  queryClient: QueryClient,
  cwd: string,
  hostId?: HostId,
): Promise<void> {
  let refreshes = activeFileWriteRefreshes.get(queryClient);
  if (!refreshes) {
    refreshes = new Map();
    activeFileWriteRefreshes.set(queryClient, refreshes);
  }
  const key = gitRefreshKey(cwd, hostId);
  const existing = refreshes.get(key);
  if (existing) {
    existing.generation += 1;
    return existing.promise;
  }
  const entry = { generation: 0, promise: Promise.resolve() };
  refreshes.set(key, entry);
  entry.promise = (async () => {
    let completed: number;
    do {
      completed = entry.generation;
      // Keep the visible patch first: status may need a separate Git process.
      await refreshGitWorkingTreeDiffsForCwd(queryClient, cwd, hostId);
      await enqueueGitRefresh(queryClient, hostId, () =>
        invalidateAndRefetchGitFamily(queryClient, gitQueryKeys.status(cwd), hostId),
      );
    } while (completed !== entry.generation);
  })().finally(() => {
    if (refreshes.get(key) === entry) refreshes.delete(key);
  });
  return entry.promise;
}

/**
 * Coalesces refreshes by repository and serializes their expensive reads per host.
 * Availability is refreshed first; active diff/PR details follow one at a time so Git UI work
 * does not fan out across every visible worktree.
 *
 * A refresh only joins an existing one while that refresh is still queued: once its reads
 * have begun they may predate whatever change triggered this request (a checkout or pull
 * that just settled), so joining would return without ever observing the new repository
 * state. In that case a fresh refresh is queued behind the running one instead.
 */
export function refreshGitQueriesForCwd(
  queryClient: QueryClient,
  cwd: string,
  depth: GitRefreshDepth = "active-details",
  scope: GitRefreshScope = "all",
  hostId?: HostId,
): Promise<void> {
  const key = gitRefreshKey(cwd, hostId);
  const existing = activeGitRefreshes.get(queryClient)?.get(key);
  if (existing && !existing.started) {
    if (depth === "active-details") existing.depth = "active-details";
    if (scope === "all") existing.includeRemote = true;
    return depth === "availability" ? existing.availability : existing.promise;
  }

  const entry: ActiveGitRefresh = {
    depth,
    includeRemote: scope === "all",
    started: false,
    availability: Promise.resolve(),
    promise: Promise.resolve(),
  };
  entry.availability = enqueueGitRefresh(queryClient, hostId, () => {
    entry.started = true;
    return refreshGitAvailability(queryClient, cwd, entry.includeRemote, hostId);
  });
  // Read entry.depth only after availability settles so a pre-start upgrade to
  // "active-details" is honored even when the original request was availability-only.
  entry.promise = entry.availability.then(() =>
    entry.depth === "active-details"
      ? refreshActiveGitDetails(queryClient, cwd, entry.includeRemote, hostId)
      : undefined,
  );
  trackGitRefresh(queryClient, key, entry);
  return depth === "availability" ? entry.availability : entry.promise;
}

/** Resolves once repository/status/branches are fresh, even when the underlying refresh
 * was upgraded to also re-read active details after the availability phase. */
export function refreshGitActionAvailability(queryClient: QueryClient, cwd: string): Promise<void> {
  return refreshGitQueriesForCwd(queryClient, cwd, "availability");
}

function cachedGitCwds(queryClient: QueryClient): string[] {
  const cwdFamilies = new Set([
    "github-repository",
    "status",
    "branches",
    "recent-commits",
    "working-tree-diff",
    "pull-request",
  ]);
  const cwds = queryClient
    .getQueryCache()
    .findAll({ queryKey: gitQueryKeys.all })
    .flatMap((query) => {
      const family = query.queryKey[1];
      const cwd = query.queryKey[2];
      return typeof family === "string" && cwdFamilies.has(family) && typeof cwd === "string"
        ? [cwd]
        : [];
    });
  return [...new Set(cwds)];
}

// excludeCwds lets a caller that already refreshed (and awaited) specific checkouts fan the
// rest out in the background without queueing duplicate refreshes for the awaited ones.
export function invalidateGitQueries(
  queryClient: QueryClient,
  options?: { readonly excludeCwds?: Iterable<string> },
) {
  const excludedCwds = new Set(options?.excludeCwds ?? []);
  return Promise.all(
    cachedGitCwds(queryClient)
      .filter((cwd) => !excludedCwds.has(cwd))
      .map((cwd) => refreshGitQueriesForCwd(queryClient, cwd)),
  );
}

// Scope live file-change invalidations so unrelated project/worktree git caches stay warm.
export function invalidateGitQueriesForCwds(
  queryClient: QueryClient,
  cwds: Iterable<string>,
  hostId?: HostId,
) {
  const uniqueCwds = [...new Set([...cwds].filter((cwd) => cwd.length > 0))];
  return Promise.all(
    uniqueCwds.map((cwd) =>
      refreshGitQueriesForCwd(queryClient, cwd, "active-details", "all", hostId),
    ),
  );
}

/**
 * Event-driven full refresh (including GitHub repository and pull requests) for checkouts
 * whose turn diff or workspace metadata just changed; see activityRefreshThrottle.
 */
export const refreshGitQueriesForCwdsAfterActivity = createActivityRefreshThrottle(
  (queryClient, cwd) => {
    void refreshGitQueriesForCwd(queryClient, cwd).catch(() => undefined);
  },
);

/**
 * Mid-turn refresh after agent tool calls: local Git state only. Pull requests and the
 * GitHub repository wait for the finalized turn diff, focus or their own polling.
 */
export const refreshLocalGitQueriesForCwdsAfterActivity = createActivityRefreshThrottle(
  (queryClient, cwd) => {
    void refreshGitQueriesForCwd(queryClient, cwd, "active-details", "local").catch(
      () => undefined,
    );
  },
);

/**
 * Refreshes the given checkouts and resolves once they are fresh; every other cached
 * repository refreshes in the background. For callers gating UI on a refresh (e.g. a
 * branch action transition) so one slow unrelated worktree cannot hold the UI busy.
 * The awaited checkouts are queued first so background work cannot delay them.
 */
export function refreshGitQueriesScoped(
  queryClient: QueryClient,
  cwds: Iterable<string>,
): Promise<void> {
  const awaitedCwds = [...new Set([...cwds].filter((cwd) => cwd.length > 0))];
  const scoped = invalidateGitQueriesForCwds(queryClient, awaitedCwds);
  void invalidateGitQueries(queryClient, { excludeCwds: awaitedCwds }).catch(() => undefined);
  return scoped.then(() => undefined);
}

/**
 * Reads for a connected host's chat (multi-host) go to that host and key by it after the
 * usual key, so a host path never shares a cache entry with the same path here and the
 * existing prefix invalidations still reach it. This computer's keys are unchanged.
 */
function hostKeyPart(hostId: HostId): readonly HostId[] {
  return hostId === LOCAL_HOST_ID ? [] : [hostId];
}

function gitApiFor(hostId: HostId) {
  if (hostId === LOCAL_HOST_ID) return ensureLocalNativeApi();
  const api = apiFor(hostId);
  if (!api) throw new Error("This host is not connected.");
  return api;
}

export function gitStatusQueryOptions(
  cwd: string | null,
  enabled = true,
  hostId: HostId = LOCAL_HOST_ID,
) {
  return queryOptions({
    queryKey: [...gitQueryKeys.status(cwd), ...hostKeyPart(hostId)],
    queryFn: async ({ client }) => {
      const readFence = capturePullRequestActionReadFence(client);
      const api = gitApiFor(hostId);
      if (!cwd) throw new Error("Git status is unavailable.");
      return preserveActivePullRequestActionGitFields(
        client,
        await api.git.status({ cwd }),
        readFence,
      );
    },
    enabled: enabled && cwd !== null,
    staleTime: GIT_STATUS_STALE_TIME_MS,
    refetchOnWindowFocus: true,
    refetchOnReconnect: "always",
    refetchInterval: GIT_STATUS_REFETCH_INTERVAL_MS,
    ...GIT_EXPENSIVE_READ_RETRY_OPTIONS,
  });
}

export function gitGithubRepositoryQueryOptions(
  cwd: string | null,
  enabled = true,
  hostId: HostId = LOCAL_HOST_ID,
) {
  return queryOptions({
    queryKey: [...gitQueryKeys.githubRepository(cwd), ...hostKeyPart(hostId)],
    queryFn: async () => {
      const api = gitApiFor(hostId);
      if (!cwd) throw new Error("GitHub repository is unavailable.");
      return api.git.githubRepository({ cwd });
    },
    enabled: enabled && cwd !== null,
    staleTime: 5 * 60_000,
    refetchOnWindowFocus: false,
    refetchOnReconnect: true,
  });
}

function resolveGitCompareRef(
  scope: GitReadWorkingTreeDiffInput["scope"],
  compareRef: string | null | undefined,
): string | null {
  if (scope !== "ref") {
    return null;
  }
  const trimmed = compareRef?.trim() ?? "";
  return trimmed.length > 0 ? trimmed : null;
}

export function gitRecentCommitsQueryOptions(input: {
  cwd: string | null;
  limit?: number;
  enabled?: boolean;
  /** The machine to run on: this computer unless the chat is a connected host's. */
  hostId?: HostId;
}) {
  const limit = input.limit ?? DEFAULT_GIT_RECENT_COMMIT_LIMIT;
  return queryOptions({
    queryKey: [
      ...gitQueryKeys.recentCommits(input.cwd, limit),
      ...hostKeyPart(input.hostId ?? LOCAL_HOST_ID),
    ],
    queryFn: async () => {
      const api = gitApiFor(input.hostId ?? LOCAL_HOST_ID);
      if (!input.cwd) throw new Error("Git commits are unavailable.");
      return api.git.listRecentCommits({ cwd: input.cwd, limit });
    },
    enabled: (input.enabled ?? true) && input.cwd !== null,
    staleTime: GIT_BRANCHES_STALE_TIME_MS,
    refetchOnWindowFocus: true,
    refetchOnReconnect: true,
  });
}

export function gitBranchesQueryOptions(cwd: string | null, hostId: HostId = LOCAL_HOST_ID) {
  return queryOptions({
    queryKey: [...gitQueryKeys.branches(cwd), ...hostKeyPart(hostId)],
    queryFn: async () => {
      const api = gitApiFor(hostId);
      if (!cwd) throw new Error("Git branches are unavailable.");
      return api.git.listBranches({ cwd });
    },
    enabled: cwd !== null,
    staleTime: GIT_BRANCHES_STALE_TIME_MS,
    refetchOnWindowFocus: true,
    refetchOnReconnect: true,
    refetchInterval: GIT_BRANCHES_REFETCH_INTERVAL_MS,
  });
}

export function gitResolvePullRequestQueryOptions(input: {
  cwd: string | null;
  reference: string | null;
  pollIntervalMs?: number;
  /** The machine to run on: this computer unless the chat is a connected host's. */
  hostId?: HostId;
}) {
  return queryOptions({
    queryKey: [
      ...gitQueryKeys.pullRequest(input.cwd),
      input.reference,
      ...hostKeyPart(input.hostId ?? LOCAL_HOST_ID),
    ],
    queryFn: async () => {
      const api = gitApiFor(input.hostId ?? LOCAL_HOST_ID);
      if (!input.cwd || !input.reference) {
        throw new Error("Pull request lookup is unavailable.");
      }
      return api.git.resolvePullRequest({ cwd: input.cwd, reference: input.reference });
    },
    enabled: input.cwd !== null && input.reference !== null,
    staleTime: 30_000,
    // A merged pull request is final; polling it forever only burns GitHub rate limit.
    refetchInterval: (query) =>
      input.pollIntervalMs === undefined || query.state.data?.pullRequest.state === "merged"
        ? false
        : input.pollIntervalMs,
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
  });
}

// Refresh cadence for the Environment panel PR section: cheap enough to poll while the
// panel is open, and event-based git invalidation covers pushes from this client.
const GIT_PR_SNAPSHOT_STALE_TIME_MS = 30_000;
const GIT_PR_SNAPSHOT_REFETCH_INTERVAL_MS = 60_000;

export function gitPullRequestSnapshotQueryOptions(input: {
  cwd: string | null;
  reference: string | null;
  enabled?: boolean;
  /** The machine to run on: this computer unless the chat is a connected host's. */
  hostId?: HostId;
}) {
  return queryOptions({
    // Shares the ["git", "pull-request", cwd] prefix so existing invalidations cover it.
    // The host comes last: readers match the reference by its position in the key.
    queryKey: [
      ...gitQueryKeys.pullRequest(input.cwd),
      "snapshot",
      input.reference,
      ...(input.hostId && input.hostId !== LOCAL_HOST_ID ? [input.hostId] : []),
    ] as const,
    queryFn: async ({ client }) => {
      const readFence = capturePullRequestActionReadFence(client);
      const api = gitApiFor(input.hostId ?? LOCAL_HOST_ID);
      if (!input.cwd || !input.reference) {
        throw new Error("Pull request snapshot is unavailable.");
      }
      return preserveActivePullRequestActionGitFields(
        client,
        await api.git.pullRequestSnapshot({ cwd: input.cwd, reference: input.reference }),
        readFence,
      );
    },
    enabled: (input.enabled ?? true) && input.cwd !== null && input.reference !== null,
    staleTime: GIT_PR_SNAPSHOT_STALE_TIME_MS,
    // Once the snapshot itself reports the PR merged/closed, stop polling it — the cached
    // git status can lag behind and would otherwise keep the interval alive.
    refetchInterval: (query) =>
      query.state.data && query.state.data.pullRequest.state !== "open"
        ? false
        : GIT_PR_SNAPSHOT_REFETCH_INTERVAL_MS,
    refetchOnWindowFocus: (query) =>
      !query.state.data || query.state.data.pullRequest.state === "open",
    refetchOnReconnect: true,
    ...GIT_EXPENSIVE_READ_RETRY_OPTIONS,
  });
}

/**
 * Line counts for the selected scope, resolved server-side.
 *
 * Separate from `gitWorkingTreeDiffQueryOptions` on purpose: the badge surfaces poll these
 * numbers every few seconds while a turn is live, and the patch they used to be derived from
 * grows with the working tree — on a 10k-line diff that meant refetching megabytes of text and
 * reparsing it on the renderer's main thread just to show `+N/-M`. The response here is three
 * integers regardless of diff size. Fetch the patch itself only when showing the diff.
 */
export function gitWorkingTreeDiffStatsQueryOptions(input: {
  cwd: string | null;
  scope?: GitReadWorkingTreeDiffInput["scope"];
  compareRef?: string | null;
  enabled?: boolean;
  refetchInterval?: number | false;
  /** The machine to run on: this computer unless the chat is a connected host's. */
  hostId?: HostId;
}) {
  const scope = input.scope ?? "workingTree";
  const compareRef = resolveGitCompareRef(scope, input.compareRef);
  const refetchInterval = input.refetchInterval;
  return queryOptions({
    queryKey: [
      ...gitQueryKeys.workingTreeDiffStats(input.cwd, scope, compareRef),
      ...hostKeyPart(input.hostId ?? LOCAL_HOST_ID),
    ],
    queryFn: async () => {
      const api = gitApiFor(input.hostId ?? LOCAL_HOST_ID);
      if (!input.cwd) {
        throw new Error("Working tree diff stats are unavailable.");
      }
      return api.git.workingTreeDiffStats({
        cwd: input.cwd,
        scope,
        ...(compareRef ? { compareRef } : {}),
      });
    },
    enabled: (input.enabled ?? true) && input.cwd !== null && (scope !== "ref" || !!compareRef),
    staleTime: GIT_WORKING_TREE_DIFF_STALE_TIME_MS,
    ...(refetchInterval !== undefined ? { refetchInterval } : {}),
    refetchOnWindowFocus: true,
    refetchOnReconnect: true,
    ...GIT_EXPENSIVE_READ_RETRY_OPTIONS,
  });
}

export function gitReadFileAtRevQueryOptions(input: {
  cwd: string | null;
  filePath: string | null;
  rev?: string | undefined;
  base?: "branch" | "index" | undefined;
  enabled?: boolean;
  /** The machine to run on: this computer unless the chat is a connected host's. */
  hostId?: HostId;
}) {
  const { cwd, filePath, base, rev } = input;
  return queryOptions({
    queryKey: [
      ...gitQueryKeys.fileAtRev(cwd, filePath, rev ?? null, base ?? null),
      ...hostKeyPart(input.hostId ?? LOCAL_HOST_ID),
    ],
    queryFn: async () => {
      const api = gitApiFor(input.hostId ?? LOCAL_HOST_ID);
      if (!cwd || !filePath) {
        throw new Error("File revision read is unavailable.");
      }
      return api.git.readFileAtRev({
        cwd,
        filePath,
        ...(rev !== undefined ? { rev } : {}),
        ...(base !== undefined ? { base } : {}),
      });
    },
    enabled: (input.enabled ?? true) && cwd !== null && filePath !== null,
    staleTime: GIT_WORKING_TREE_DIFF_STALE_TIME_MS,
  });
}

export function gitWorkingTreeDiffQueryOptions(input: {
  cwd: string | null;
  scope?: GitReadWorkingTreeDiffInput["scope"];
  compareRef?: string | null;
  filePath?: string | null | undefined;
  enabled?: boolean;
  refetchInterval?: number | false;
  /** The machine to run on: this computer unless the chat is a connected host's. */
  hostId?: HostId;
}) {
  const scope = input.scope ?? "workingTree";
  const compareRef = resolveGitCompareRef(scope, input.compareRef);
  const refetchInterval = input.refetchInterval;
  return queryOptions({
    queryKey: [
      ...gitQueryKeys.workingTreeDiff(input.cwd, scope, compareRef, input.filePath ?? null),
      ...hostKeyPart(input.hostId ?? LOCAL_HOST_ID),
    ],
    queryFn: async () => {
      const api = gitApiFor(input.hostId ?? LOCAL_HOST_ID);
      if (!input.cwd) {
        throw new Error("Working tree diff is unavailable.");
      }
      return api.git.readWorkingTreeDiff({
        cwd: input.cwd,
        scope,
        ...(compareRef ? { compareRef } : {}),
        ...(input.filePath ? { filePath: input.filePath } : {}),
      });
    },
    enabled: (input.enabled ?? true) && input.cwd !== null && (scope !== "ref" || !!compareRef),
    staleTime: GIT_WORKING_TREE_DIFF_STALE_TIME_MS,
    ...(refetchInterval !== undefined ? { refetchInterval } : {}),
    refetchOnWindowFocus: true,
    refetchOnReconnect: true,
    ...GIT_EXPENSIVE_READ_RETRY_OPTIONS,
  });
}

export function gitBlameLineQueryOptions(input: {
  cwd: string | null;
  filePath: string | null;
  line: number | null;
  rev?: string | undefined;
  base?: "branch" | undefined;
  enabled?: boolean;
  /** The machine to run on: this computer unless the chat is a connected host's. */
  hostId?: HostId;
}) {
  const rev = input.rev ?? null;
  const base = input.base ?? null;
  return queryOptions({
    queryKey: [
      ...gitQueryKeys.blameLine(input.cwd, input.filePath, input.line, rev, base),
      ...hostKeyPart(input.hostId ?? LOCAL_HOST_ID),
    ],
    queryFn: async () => {
      const api = gitApiFor(input.hostId ?? LOCAL_HOST_ID);
      if (!input.cwd || !input.filePath || input.line === null) {
        throw new Error("Git blame is unavailable.");
      }
      return api.git.blameLine({
        cwd: input.cwd,
        filePath: input.filePath,
        line: input.line,
        ...(rev !== null ? { rev } : {}),
        ...(base !== null ? { base } : {}),
      });
    },
    enabled:
      (input.enabled ?? true) &&
      input.cwd !== null &&
      input.filePath !== null &&
      input.line !== null,
    staleTime: GIT_BLAME_LINE_STALE_TIME_MS,
    retry: false,
  });
}

type GitMutationInvalidation = "all" | "cwd";
type GitMutationInvalidateOn = "success" | "settled";

// Shared scaffolding for cwd-bound git mutations: resolve the native API, guard a
// missing cwd with a clear message, run the single call, then invalidate git
// caches — globally or scoped to this cwd — on success or settle. Keeps each
// mutation definition down to its key + the one API call it performs.
function makeGitMutationOptions<TArgs, TResult>(config: {
  cwd: string | null;
  queryClient: QueryClient;
  mutationKey: readonly unknown[];
  unavailableMessage: string;
  run: (api: NativeApi, cwd: string, args: TArgs) => Promise<TResult>;
  invalidate?: GitMutationInvalidation;
  invalidateOn?: GitMutationInvalidateOn;
  awaitInvalidation?: boolean;
  /** The machine to run on: this computer unless the chat is a connected host's. */
  hostId?: HostId;
}) {
  const invalidate = config.invalidate ?? "all";
  const invalidateOn = config.invalidateOn ?? "settled";
  const runInvalidation = async () => {
    if (invalidate === "cwd") {
      if (config.cwd) {
        await invalidateGitQueriesForCwds(config.queryClient, [config.cwd], config.hostId);
      }
      return;
    }
    await invalidateGitQueries(config.queryClient);
  };
  const handleInvalidation =
    config.awaitInvalidation === false
      ? () => {
          void runInvalidation().catch(() => undefined);
        }
      : runInvalidation;

  return mutationOptions({
    mutationKey: config.mutationKey,
    mutationFn: async (args: TArgs) => {
      const api = gitApiFor(config.hostId ?? LOCAL_HOST_ID);
      if (!config.cwd) throw new Error(config.unavailableMessage);
      return config.run(api, config.cwd, args);
    },
    ...(invalidateOn === "success"
      ? { onSuccess: handleInvalidation }
      : { onSettled: handleInvalidation }),
  });
}

export function gitInitMutationOptions(input: {
  cwd: string | null;
  queryClient: QueryClient;
  hostId?: HostId;
}) {
  return makeGitMutationOptions<void, void>({
    cwd: input.cwd,
    queryClient: input.queryClient,
    ...(input.hostId ? { hostId: input.hostId } : {}),
    mutationKey: gitMutationKeys.init(input.cwd),
    unavailableMessage: "Git init is unavailable.",
    invalidateOn: "success",
    run: (api, cwd) => api.git.init({ cwd }),
  });
}

export function gitStageFilesMutationOptions(input: {
  cwd: string | null;
  queryClient: QueryClient;
  /** The machine to run on: this computer unless the chat is a connected host's. */
  hostId?: HostId;
}) {
  return makeGitMutationOptions<readonly string[], { ok: boolean }>({
    cwd: input.cwd,
    queryClient: input.queryClient,
    ...(input.hostId ? { hostId: input.hostId } : {}),
    mutationKey: gitMutationKeys.stageFiles(input.cwd),
    unavailableMessage: "Staging is unavailable.",
    invalidate: "cwd",
    run: (api, cwd, paths) => {
      if (paths.length === 0) throw new Error("No files selected to stage.");
      return api.git.stageFiles({ cwd, paths: [...paths] });
    },
  });
}

export function gitUnstageFilesMutationOptions(input: {
  cwd: string | null;
  queryClient: QueryClient;
  /** The machine to run on: this computer unless the chat is a connected host's. */
  hostId?: HostId;
}) {
  return makeGitMutationOptions<readonly string[], { ok: boolean }>({
    cwd: input.cwd,
    queryClient: input.queryClient,
    ...(input.hostId ? { hostId: input.hostId } : {}),
    mutationKey: gitMutationKeys.unstageFiles(input.cwd),
    unavailableMessage: "Unstaging is unavailable.",
    invalidate: "cwd",
    run: (api, cwd, paths) => {
      if (paths.length === 0) throw new Error("No files selected to unstage.");
      return api.git.unstageFiles({ cwd, paths: [...paths] });
    },
  });
}

export function gitRunStackedActionMutationOptions(input: {
  cwd: string | null;
  queryClient: QueryClient;
  model?: string | null;
  modelSelection?: ModelSelection | null;
  codexHomePath?: string | null;
  providerOptions?: ProviderStartOptions | null;
  /** The machine to run on: this computer unless the chat is a connected host's. */
  hostId?: HostId;
}) {
  return makeGitMutationOptions<
    {
      actionId: string;
      action: GitStackedAction;
      commitMessage?: string;
      featureBranch?: boolean;
      filePaths?: string[];
      prTitle?: string;
      prBody?: string;
      prDraft?: boolean;
      allowDirtyWorkingTree?: boolean;
    },
    Awaited<ReturnType<NativeApi["git"]["runStackedAction"]>>
  >({
    cwd: input.cwd,
    queryClient: input.queryClient,
    ...(input.hostId ? { hostId: input.hostId } : {}),
    mutationKey: gitMutationKeys.runStackedAction(input.cwd),
    unavailableMessage: "Git action is unavailable.",
    invalidate: "cwd",
    awaitInvalidation: false,
    run: (
      api,
      cwd,
      {
        actionId,
        action,
        commitMessage,
        featureBranch,
        filePaths,
        prTitle,
        prBody,
        prDraft,
        allowDirtyWorkingTree,
      },
    ) =>
      api.git.runStackedAction({
        actionId,
        cwd,
        action,
        ...(commitMessage ? { commitMessage } : {}),
        ...(featureBranch ? { featureBranch } : {}),
        ...(filePaths ? { filePaths } : {}),
        ...(prTitle ? { prTitle } : {}),
        ...(prBody ? { prBody } : {}),
        ...(prDraft !== undefined ? { prDraft } : {}),
        ...(allowDirtyWorkingTree ? { allowDirtyWorkingTree } : {}),
        ...(input.codexHomePath ? { codexHomePath: input.codexHomePath } : {}),
        ...(input.model ? { textGenerationModel: input.model } : {}),
        ...(input.modelSelection ? { textGenerationModelSelection: input.modelSelection } : {}),
        ...(input.providerOptions ? { providerOptions: input.providerOptions } : {}),
      }),
  });
}

export function gitPullMutationOptions(input: {
  cwd: string | null;
  queryClient: QueryClient;
  hostId?: HostId;
}) {
  return makeGitMutationOptions<void, Awaited<ReturnType<NativeApi["git"]["pull"]>>>({
    cwd: input.cwd,
    queryClient: input.queryClient,
    ...(input.hostId ? { hostId: input.hostId } : {}),
    mutationKey: gitMutationKeys.pull(input.cwd),
    unavailableMessage: "Git pull is unavailable.",
    invalidate: "cwd",
    awaitInvalidation: false,
    run: (api, cwd) => api.git.pull({ cwd }),
  });
}

export function gitCreateDetachedWorktreeMutationOptions(input: {
  queryClient: QueryClient;
  hostId?: HostId;
}) {
  return mutationOptions({
    mutationFn: async ({
      cwd,
      ref,
      path,
      copyChangesFrom,
      newBranch,
      progressId,
      startFromUpstream,
    }: {
      cwd: string;
      ref: string;
      path?: string | null;
      copyChangesFrom?: string;
      newBranch?: string;
      progressId?: string;
      startFromUpstream?: boolean;
    }) => {
      const api = gitApiFor(input.hostId ?? LOCAL_HOST_ID);
      if (!cwd) throw new Error("Git worktree creation is unavailable.");
      return api.git.createDetachedWorktree({
        cwd,
        ref,
        path: path ?? null,
        ...(copyChangesFrom ? { copyChangesFrom } : {}),
        ...(newBranch ? { newBranch } : {}),
        ...(progressId ? { progressId } : {}),
        ...(startFromUpstream ? { startFromUpstream } : {}),
      });
    },
    mutationKey: ["git", "mutation", "create-detached-worktree"] as const,
    onSettled: async () => {
      await invalidateGitQueries(input.queryClient);
    },
  });
}

export function gitRemoveWorktreeMutationOptions(input: {
  queryClient: QueryClient;
  hostId?: HostId;
}) {
  return mutationOptions({
    mutationFn: async ({
      cwd,
      path,
      force,
      archiveCleanup,
      reclaimTemporaryBranch = true,
    }: GitRemoveWorktreeInput) => {
      const api = gitApiFor(input.hostId ?? LOCAL_HOST_ID);
      if (!cwd) throw new Error("Git worktree removal is unavailable.");
      // Every UI removal retires a thread-scoped managed worktree, so its
      // temporary saint/* branch (if any) is reclaimed with it.
      return api.git.removeWorktree({ cwd, path, force, reclaimTemporaryBranch, archiveCleanup });
    },
    mutationKey: ["git", "mutation", "remove-worktree"] as const,
    onSettled: async () => {
      await invalidateGitQueries(input.queryClient);
    },
  });
}

export function gitPreparePullRequestThreadMutationOptions(input: {
  cwd: string | null;
  queryClient: QueryClient;
  /** The machine to run on: this computer unless the chat is a connected host's. */
  hostId?: HostId;
}) {
  return makeGitMutationOptions<
    // `cwd` targets another checkout of the same repository (a second project on one repo);
    // the prepare step invalidates every git query, so the cache stays correct either way.
    { reference: string; mode: "local" | "worktree"; cwd?: string | undefined },
    Awaited<ReturnType<NativeApi["git"]["preparePullRequestThread"]>>
  >({
    cwd: input.cwd,
    queryClient: input.queryClient,
    ...(input.hostId ? { hostId: input.hostId } : {}),
    mutationKey: gitMutationKeys.preparePullRequestThread(input.cwd),
    unavailableMessage: "Pull request thread preparation is unavailable.",
    // The result already identifies the prepared checkout. Opening its draft must not
    // wait for status/diff refreshes in every cached project and worktree.
    awaitInvalidation: false,
    run: (api, cwd, { reference, mode, cwd: targetCwd }) =>
      api.git.preparePullRequestThread({ cwd: targetCwd ?? cwd, reference, mode }),
  });
}

export function gitHandoffThreadMutationOptions(input: {
  cwd: string | null;
  queryClient: QueryClient;
  /** The machine to run on: this computer unless the chat is a connected host's. */
  hostId?: HostId;
}) {
  return makeGitMutationOptions<
    Omit<GitHandoffThreadInput, "cwd">,
    Awaited<ReturnType<NativeApi["git"]["handoffThread"]>>
  >({
    cwd: input.cwd,
    queryClient: input.queryClient,
    ...(input.hostId ? { hostId: input.hostId } : {}),
    mutationKey: gitMutationKeys.handoffThread(input.cwd),
    unavailableMessage: "Git handoff is unavailable.",
    run: (api, cwd, request) => api.git.handoffThread({ cwd, ...request }),
  });
}
