import type {
  ProjectCreateLocalFilePreviewGrantResult,
  ProjectEntry,
  ProjectListDirectoriesResult,
  ProjectReadFileResult,
  ProjectResolveOutOfRootFileReferenceResult,
  ProjectDiscoverScriptsResult,
  ProjectSearchContentResult,
  ProjectSearchEntriesResult,
  ProjectSearchLocalEntriesResult,
} from "@saint/contracts";
import { PROJECT_SEARCH_CONTENT_MIN_QUERY_LENGTH } from "@saint/contracts";
import { isLocalAbsolutePath } from "@saint/shared/path";
import { keepPreviousData, queryOptions, type QueryClient } from "@tanstack/react-query";
import { LOCAL_HOST_ID, type HostId } from "@saint/shared/hostId";
import { ensureLocalNativeApi } from "~/nativeApi";
import { apiFor } from "../hosts/hostApi";
import {
  EXPENSIVE_READ_RETRY_OPTIONS,
  expensiveReadErrorRefetchInterval,
} from "./expensiveReadRetry";
import { createActivityRefreshThrottle } from "./activityRefreshThrottle";
import { resolveWorkspaceFileReferenceBatched } from "./workspaceFileReferenceBatch";

export const projectQueryKeys = {
  all: ["projects"] as const,
  listDirectories: (
    cwd: string | null,
    relativePath: string | null,
    includeFiles: boolean,
    includeHidden = false,
  ) => ["projects", "list-directories", cwd, relativePath, includeFiles, includeHidden] as const,
  readFile: (cwd: string | null, relativePath: string | null) =>
    ["projects", "read-file", cwd, relativePath] as const,
  readFilePart: (cwd: string | null, relativePath: string | null, part: number, revision: number) =>
    ["projects", "read-file-part", cwd, relativePath, part, revision] as const,
  localPreviewGrant: (path: string | null) => ["projects", "local-preview-grant", path] as const,
  resolveOutOfRootFileReference: (cwd: string | null, relativePath: string | null) =>
    ["projects", "resolve-out-of-root-file-reference", cwd, relativePath] as const,
  resolveWorkspaceFileReference: (cwd: string | null, relativePath: string | null) =>
    ["projects", "resolve-workspace-file-reference", cwd, relativePath] as const,
  discoverScripts: (cwd: string | null, depth: number) =>
    ["projects", "discover-scripts", cwd, depth] as const,
  searchEntries: (
    cwd: string | null,
    query: string,
    limit: number,
    kind: ProjectEntry["kind"] | null = null,
  ) => ["projects", "search-entries", cwd, query, limit, kind] as const,
  searchLocalEntries: (rootPath: string | null, query: string, limit: number) =>
    ["projects", "search-local-entries", rootPath, query, limit] as const,
  searchContent: (cwd: string | null, query: string, limit: number) =>
    ["projects", "search-content", cwd, query, limit] as const,
};

/**
 * Reads for a connected host's chat (multi-host) go to that host and key by it after the usual
 * key, so a host path never shares a cache entry with the same path here and prefix
 * invalidations still reach it. This computer's keys are unchanged.
 */
export function withHostKey<const Key extends readonly unknown[]>(key: Key, hostId: HostId) {
  return hostId === LOCAL_HOST_ID ? key : ([...key, hostId] as const);
}

export function projectApiFor(hostId: HostId) {
  if (hostId === LOCAL_HOST_ID) return ensureLocalNativeApi();
  const api = apiFor(hostId);
  if (!api) throw new Error("This host is not connected.");
  return api;
}

interface ActiveProjectFileRefresh {
  requestedGeneration: number;
  promise: Promise<void>;
}

const activeProjectFileRefreshes = new WeakMap<
  QueryClient,
  Map<string, ActiveProjectFileRefresh>
>();

/**
 * Revalidates one active file read from scratch. A watcher can emit while the
 * initial read is still in flight; invalidation alone would join that older
 * fetch and let pre-change contents become the new cache value.
 */
export function refetchFreshProjectFileQuery(
  queryClient: QueryClient,
  input: {
    readonly cwd: string | null;
    readonly relativePath: string | null;
    readonly hostId?: HostId;
  },
): Promise<void> {
  const queryKey = withHostKey(
    projectQueryKeys.readFile(input.cwd, input.relativePath),
    input.hostId ?? LOCAL_HOST_ID,
  );
  const refreshKey = JSON.stringify(queryKey);
  let refreshes = activeProjectFileRefreshes.get(queryClient);
  if (!refreshes) {
    refreshes = new Map();
    activeProjectFileRefreshes.set(queryClient, refreshes);
  }
  const existing = refreshes.get(refreshKey);
  if (existing) {
    existing.requestedGeneration += 1;
    void queryClient
      .cancelQueries({ queryKey, exact: true, fetchStatus: "fetching" })
      .catch(() => undefined);
    return existing.promise;
  }

  const entry: ActiveProjectFileRefresh = {
    requestedGeneration: 1,
    promise: Promise.resolve(),
  };
  refreshes.set(refreshKey, entry);
  entry.promise = (async () => {
    let completedGeneration = 0;
    while (completedGeneration < entry.requestedGeneration) {
      const targetGeneration = entry.requestedGeneration;
      await queryClient.invalidateQueries({ queryKey, exact: true, refetchType: "none" });
      await queryClient.cancelQueries({ queryKey, exact: true, fetchStatus: "fetching" });
      await queryClient.refetchQueries(
        { queryKey, exact: true, type: "active" },
        { cancelRefetch: true },
      );
      completedGeneration = targetGeneration;
    }
  })().finally(() => {
    if (refreshes.get(refreshKey) === entry) {
      refreshes.delete(refreshKey);
    }
  });
  return entry.promise;
}

// Scope live file-change invalidations to one workspace so unrelated
// project/worktree caches stay warm (mirrors invalidateGitQueriesForCwds).
export function invalidateProjectFileQueriesForCwds(
  queryClient: QueryClient,
  cwds: Iterable<string>,
) {
  const uniqueCwds = [...new Set([...cwds].filter((cwd) => cwd.length > 0))];
  return Promise.all(
    uniqueCwds.flatMap((cwd) => [
      queryClient.invalidateQueries({ queryKey: ["projects", "list-directories", cwd] as const }),
      queryClient.invalidateQueries({ queryKey: ["projects", "read-file", cwd] as const }),
      queryClient.invalidateQueries({
        queryKey: ["projects", "resolve-out-of-root-file-reference", cwd] as const,
      }),
      queryClient.invalidateQueries({
        queryKey: ["projects", "resolve-workspace-file-reference", cwd] as const,
      }),
      queryClient.invalidateQueries({ queryKey: ["projects", "search-entries", cwd] as const }),
    ]),
  );
}

/** Mid-turn file-change refresh for workspaces running agents just touched; see activityRefreshThrottle. */
export const invalidateProjectFileQueriesForCwdsAfterActivity = createActivityRefreshThrottle(
  (queryClient, cwd) => {
    void invalidateProjectFileQueriesForCwds(queryClient, [cwd]);
  },
);

/**
 * Once a turn's diff is finalized, the workspace's other cwd-keyed project caches
 * (script discovery, content and local searches) may be stale too. File queries are
 * left to invalidateProjectFileQueriesForCwdsAfterActivity, which the same event feeds.
 */
export function invalidateSettledTurnProjectQueriesForCwds(
  queryClient: QueryClient,
  cwds: Iterable<string>,
) {
  const uniqueCwds = [...new Set([...cwds].filter((cwd) => cwd.length > 0))];
  return Promise.all(
    uniqueCwds.flatMap((cwd) => [
      queryClient.invalidateQueries({ queryKey: ["projects", "discover-scripts", cwd] as const }),
      queryClient.invalidateQueries({ queryKey: ["projects", "search-content", cwd] as const }),
      queryClient.invalidateQueries({
        queryKey: ["projects", "search-local-entries", cwd] as const,
      }),
    ]),
  );
}

const DEFAULT_SEARCH_ENTRIES_LIMIT = 80;
const DEFAULT_LIST_DIRECTORIES_STALE_TIME = 15_000;
const DEFAULT_SEARCH_ENTRIES_STALE_TIME = 15_000;
const DEFAULT_DISCOVER_SCRIPTS_DEPTH = 2;
const DEFAULT_DISCOVER_SCRIPTS_STALE_TIME = 30_000;
const DEFAULT_SEARCH_LOCAL_ENTRIES_LIMIT = 50;
const DEFAULT_SEARCH_LOCAL_ENTRIES_STALE_TIME = 10_000;
const DEFAULT_SEARCH_CONTENT_LIMIT = 50;
const DEFAULT_SEARCH_CONTENT_STALE_TIME = 10_000;
// Mirrors the schema bound in contracts: below this length the server would
// reject the request at decode time, so the query must stay disabled.
export const SEARCH_CONTENT_MIN_QUERY_LENGTH = PROJECT_SEARCH_CONTENT_MIN_QUERY_LENGTH;
const DEFAULT_READ_FILE_STALE_TIME = 5_000;
const DEFAULT_WORKSPACE_FILE_REFERENCE_STALE_TIME = 15_000;
const LOCAL_PREVIEW_GRANT_REFRESH_SAFETY_MS = 15_000;
const LOCAL_PREVIEW_GRANT_MIN_REFETCH_INTERVAL_MS = 1_000;
export const LOCAL_PREVIEW_GRANT_MAX_REFETCH_INTERVAL_MS = 30_000;
const EMPTY_SEARCH_ENTRIES_RESULT: ProjectSearchEntriesResult = {
  entries: [],
  truncated: false,
};
const EMPTY_DISCOVER_SCRIPTS_RESULT: ProjectDiscoverScriptsResult = {
  targets: [],
};
const EMPTY_SEARCH_LOCAL_ENTRIES_RESULT: ProjectSearchLocalEntriesResult = {
  entries: [],
  truncated: false,
};
const EMPTY_SEARCH_CONTENT_RESULT: ProjectSearchContentResult = {
  matches: [],
  truncated: false,
};
const ABSOLUTE_LOCAL_READ_CWD = "/";

// Fire-and-forget warm-up of the server's workspace search index, called when
// the search palette opens so the first keystroke's query never pays for a
// cold index build. Failures are irrelevant: the search itself builds the
// index anyway, just later.
export function prewarmProjectSearchIndex(
  cwd: string | null,
  hostId: HostId = LOCAL_HOST_ID,
): void {
  if (!cwd) return;
  try {
    void projectApiFor(hostId)
      .projects.prewarmSearchIndex({ cwd })
      .catch(() => undefined);
  } catch {
    // Native API not ready yet — nothing to warm.
  }
}

export function isLocalPreviewGrantUsable(
  grant: Pick<ProjectCreateLocalFilePreviewGrantResult, "expiresAt"> | null | undefined,
  nowMs = Date.now(),
): boolean {
  const expiresAtMs = Date.parse(grant?.expiresAt ?? "");
  return (
    Number.isFinite(expiresAtMs) &&
    expiresAtMs > nowMs + LOCAL_PREVIEW_GRANT_MIN_REFETCH_INTERVAL_MS
  );
}

// Refresh short-lived preview grants while a file pane is open, with a cap so
// backend restarts recover quickly instead of waiting for the full token TTL.
export function localPreviewGrantRefetchIntervalMs(
  grant: Pick<ProjectCreateLocalFilePreviewGrantResult, "expiresAt"> | null | undefined,
  nowMs = Date.now(),
): number | false {
  if (!grant) {
    return false;
  }
  const expiresAtMs = Date.parse(grant.expiresAt);
  if (!Number.isFinite(expiresAtMs)) {
    return LOCAL_PREVIEW_GRANT_MAX_REFETCH_INTERVAL_MS;
  }
  const refreshInMs = expiresAtMs - nowMs - LOCAL_PREVIEW_GRANT_REFRESH_SAFETY_MS;
  return Math.max(
    LOCAL_PREVIEW_GRANT_MIN_REFETCH_INTERVAL_MS,
    Math.min(LOCAL_PREVIEW_GRANT_MAX_REFETCH_INTERVAL_MS, refreshInMs),
  );
}

export function projectListDirectoriesQueryOptions(input: {
  cwd: string | null;
  relativePath?: string | null;
  includeFiles?: boolean;
  includeHidden?: boolean;
  enabled?: boolean;
  staleTime?: number;
  hostId?: HostId;
}) {
  const relativePath = input.relativePath?.trim() || null;
  const includeFiles = input.includeFiles ?? true;
  const includeHidden = input.includeHidden ?? false;
  const hostId = input.hostId ?? LOCAL_HOST_ID;
  return queryOptions<ProjectListDirectoriesResult>({
    queryKey: withHostKey(
      projectQueryKeys.listDirectories(input.cwd, relativePath, includeFiles, includeHidden),
      hostId,
    ),
    queryFn: async () => {
      const api = projectApiFor(hostId);
      if (!input.cwd) {
        throw new Error("Workspace directory listing is unavailable.");
      }
      return api.projects.listDirectories({
        cwd: input.cwd,
        includeFiles,
        markIgnored: true,
        ...(includeHidden ? { includeHidden } : {}),
        ...(relativePath ? { relativePath } : {}),
      });
    },
    enabled: (input.enabled ?? true) && input.cwd !== null,
    staleTime: input.staleTime ?? DEFAULT_LIST_DIRECTORIES_STALE_TIME,
    placeholderData: (previous) => previous ?? { entries: [] },
  });
}

export function projectReadFileQueryOptions(input: {
  cwd: string | null;
  relativePath: string | null;
  previewGrant?: string | null | undefined;
  enabled?: boolean;
  staleTime?: number;
  hostId?: HostId;
}) {
  const hostId = input.hostId ?? LOCAL_HOST_ID;
  const effectiveCwd =
    input.cwd ??
    (input.relativePath !== null && isLocalAbsolutePath(input.relativePath)
      ? ABSOLUTE_LOCAL_READ_CWD
      : null);
  return queryOptions<ProjectReadFileResult>({
    queryKey: withHostKey(projectQueryKeys.readFile(input.cwd, input.relativePath), hostId),
    queryFn: async ({ signal }) => {
      const api = projectApiFor(hostId);
      if (!effectiveCwd || !input.relativePath) {
        throw new Error("Workspace file read is unavailable.");
      }
      return api.projects.readFile(
        {
          cwd: effectiveCwd,
          relativePath: input.relativePath,
          ...(input.previewGrant ? { previewGrant: input.previewGrant } : {}),
        },
        { signal },
      );
    },
    enabled: (input.enabled ?? true) && effectiveCwd !== null && input.relativePath !== null,
    staleTime: input.staleTime ?? DEFAULT_READ_FILE_STALE_TIME,
    // File-not-found must surface immediately for out-of-root relocation.
    // Capacity is retried in-place by the transport; do not stack another budget.
    retry: false,
    refetchInterval: expensiveReadErrorRefetchInterval,
  });
}

export function projectResolveWorkspaceFileReferenceQueryOptions(input: {
  cwd: string | null;
  relativePath: string | null;
  enabled?: boolean;
  hostId?: HostId;
}) {
  const hostId = input.hostId ?? LOCAL_HOST_ID;
  return queryOptions<string | null>({
    queryKey: withHostKey(
      projectQueryKeys.resolveWorkspaceFileReference(input.cwd, input.relativePath),
      hostId,
    ),
    queryFn: () => {
      if (!input.cwd || !input.relativePath) {
        throw new Error("Workspace file reference resolution is unavailable.");
      }
      return resolveWorkspaceFileReferenceBatched({
        hostId,
        cwd: input.cwd,
        relativePath: input.relativePath,
      });
    },
    enabled:
      (input.enabled ?? true) &&
      input.cwd !== null &&
      input.relativePath !== null &&
      typeof window !== "undefined",
    staleTime: DEFAULT_WORKSPACE_FILE_REFERENCE_STALE_TIME,
    ...EXPENSIVE_READ_RETRY_OPTIONS,
  });
}

// Locates a workspace-relative reference that failed to read because it never
// existed under the workspace root: the server retries it against ancestors of
// the root (bounded to the home directory) and returns the real absolute path,
// or null. The caller then reopens the file through the preview-grant flow.
export function projectResolveOutOfRootFileReferenceQueryOptions(input: {
  cwd: string | null;
  relativePath: string | null;
  enabled?: boolean;
  hostId?: HostId;
}) {
  const hostId = input.hostId ?? LOCAL_HOST_ID;
  return queryOptions<ProjectResolveOutOfRootFileReferenceResult>({
    queryKey: withHostKey(
      projectQueryKeys.resolveOutOfRootFileReference(input.cwd, input.relativePath),
      hostId,
    ),
    queryFn: async () => {
      const api = projectApiFor(hostId);
      if (!input.cwd || !input.relativePath) {
        throw new Error("Out-of-root file reference resolution is unavailable.");
      }
      return api.projects.resolveOutOfRootFileReference({
        cwd: input.cwd,
        relativePath: input.relativePath,
      });
    },
    enabled:
      (input.enabled ?? true) &&
      input.cwd !== null &&
      input.relativePath !== null &&
      typeof window !== "undefined",
    staleTime: 30_000,
  });
}

/** One part of a file that is too large or not text: to look at, never to save. */
export function projectReadFilePartQueryOptions(input: {
  cwd: string | null;
  relativePath: string | null;
  previewGrant: string | null;
  part: number;
  /** Changes when the file was read again, so that its parts are too. */
  revision: number;
  enabled: boolean;
  hostId: HostId;
}) {
  const { cwd, relativePath, previewGrant, part, revision, hostId } = input;
  return queryOptions<ProjectReadFileResult>({
    // The grant is left out: it is renewed all the time.
    queryKey: withHostKey(projectQueryKeys.readFilePart(cwd, relativePath, part, revision), hostId),
    queryFn: () => {
      if (!relativePath) throw new Error("Workspace file read is unavailable.");
      return projectApiFor(hostId).projects.readFile({
        cwd: cwd ?? ABSOLUTE_LOCAL_READ_CWD,
        relativePath,
        ...(previewGrant ? { previewGrant } : {}),
        part,
      });
    },
    enabled: input.enabled,
    // The part before stays until the next one is there, but never that of another file.
    placeholderData: (previous, query) => {
      const [, , ofCwd, ofPath, , , ofHost = LOCAL_HOST_ID] = query?.queryKey ?? [];
      return ofCwd === cwd && ofPath === relativePath && ofHost === hostId ? previous : undefined;
    },
    staleTime: Infinity,
    // A part is a megabyte: only a few stay in memory.
    gcTime: 15_000,
    ...EXPENSIVE_READ_RETRY_OPTIONS,
  });
}

export function projectLocalPreviewGrantQueryOptions(input: {
  path: string | null;
  enabled?: boolean;
  staleTime?: number;
  /** The grant is valid only on the server that serves the file. */
  hostId?: HostId;
}) {
  const hostId = input.hostId ?? LOCAL_HOST_ID;
  return queryOptions<ProjectCreateLocalFilePreviewGrantResult>({
    queryKey: withHostKey(projectQueryKeys.localPreviewGrant(input.path), hostId),
    queryFn: async () => {
      const api = projectApiFor(hostId);
      if (!input.path) {
        throw new Error("Local file preview grant is unavailable.");
      }
      return api.projects.createLocalFilePreviewGrant({ path: input.path });
    },
    enabled: (input.enabled ?? true) && input.path !== null,
    staleTime: input.staleTime ?? 60_000,
    refetchInterval: (query) => localPreviewGrantRefetchIntervalMs(query.state.data),
  });
}

export function projectDiscoverScriptsQueryOptions(input: {
  cwd: string | null;
  enabled?: boolean;
  depth?: number;
  staleTime?: number;
  hostId?: HostId;
}) {
  const depth = input.depth ?? DEFAULT_DISCOVER_SCRIPTS_DEPTH;
  const hostId = input.hostId ?? LOCAL_HOST_ID;
  return queryOptions({
    queryKey: withHostKey(projectQueryKeys.discoverScripts(input.cwd, depth), hostId),
    queryFn: async () => {
      const api = projectApiFor(hostId);
      if (!input.cwd) {
        throw new Error("Project script discovery is unavailable.");
      }
      return api.projects.discoverScripts({
        cwd: input.cwd,
        depth,
      });
    },
    enabled: (input.enabled ?? true) && input.cwd !== null,
    staleTime: input.staleTime ?? DEFAULT_DISCOVER_SCRIPTS_STALE_TIME,
    placeholderData: (previous) => previous ?? EMPTY_DISCOVER_SCRIPTS_RESULT,
  });
}

export function projectSearchEntriesQueryOptions(input: {
  cwd: string | null;
  query: string;
  enabled?: boolean;
  kind?: ProjectEntry["kind"];
  limit?: number;
  staleTime?: number;
  hostId?: HostId;
}) {
  const limit = input.limit ?? DEFAULT_SEARCH_ENTRIES_LIMIT;
  const hostId = input.hostId ?? LOCAL_HOST_ID;
  return queryOptions({
    queryKey: withHostKey(
      projectQueryKeys.searchEntries(input.cwd, input.query, limit, input.kind ?? null),
      hostId,
    ),
    queryFn: async () => {
      const api = projectApiFor(hostId);
      if (!input.cwd) {
        throw new Error("Workspace entry search is unavailable.");
      }
      return api.projects.searchEntries({
        cwd: input.cwd,
        query: input.query,
        limit,
        ...(input.kind ? { kind: input.kind } : {}),
      });
    },
    enabled: (input.enabled ?? true) && input.cwd !== null && input.query.length > 0,
    staleTime: input.staleTime ?? DEFAULT_SEARCH_ENTRIES_STALE_TIME,
    placeholderData: (previous) => previous ?? EMPTY_SEARCH_ENTRIES_RESULT,
    ...EXPENSIVE_READ_RETRY_OPTIONS,
  });
}

export function projectSearchLocalEntriesQueryOptions(input: {
  rootPath: string | null;
  query: string;
  enabled?: boolean;
  limit?: number;
  includeFiles?: boolean;
  staleTime?: number;
  hostId?: HostId;
}) {
  const limit = input.limit ?? DEFAULT_SEARCH_LOCAL_ENTRIES_LIMIT;
  const trimmedQuery = input.query.trim();
  const hostId = input.hostId ?? LOCAL_HOST_ID;
  return queryOptions({
    queryKey: withHostKey(
      projectQueryKeys.searchLocalEntries(input.rootPath, trimmedQuery, limit),
      hostId,
    ),
    queryFn: async ({ signal }) => {
      const api = projectApiFor(hostId);
      if (!input.rootPath) {
        throw new Error("Local entry search is unavailable.");
      }
      return api.projects.searchLocalEntries(
        {
          rootPath: input.rootPath,
          query: trimmedQuery,
          limit,
          ...(input.includeFiles !== undefined ? { includeFiles: input.includeFiles } : {}),
        },
        { signal },
      );
    },
    enabled: (input.enabled ?? true) && input.rootPath !== null && trimmedQuery.length >= 2,
    staleTime: input.staleTime ?? DEFAULT_SEARCH_LOCAL_ENTRIES_STALE_TIME,
    placeholderData: (previous) => previous ?? EMPTY_SEARCH_LOCAL_ENTRIES_RESULT,
    ...EXPENSIVE_READ_RETRY_OPTIONS,
  });
}

export function projectSearchContentQueryOptions(input: {
  cwd: string | null;
  query: string;
  enabled?: boolean;
  limit?: number;
  staleTime?: number;
  hostId?: HostId;
}) {
  const limit = input.limit ?? DEFAULT_SEARCH_CONTENT_LIMIT;
  const trimmedQuery = input.query.trim();
  const hostId = input.hostId ?? LOCAL_HOST_ID;
  return queryOptions({
    queryKey: withHostKey(projectQueryKeys.searchContent(input.cwd, trimmedQuery, limit), hostId),
    queryFn: async ({ signal }) => {
      const api = projectApiFor(hostId);
      if (!input.cwd) {
        throw new Error("Workspace content search is unavailable.");
      }
      return api.projects.searchContent(
        {
          cwd: input.cwd,
          query: trimmedQuery,
          limit,
        },
        { signal },
      );
    },
    enabled:
      (input.enabled ?? true) &&
      input.cwd !== null &&
      trimmedQuery.length >= SEARCH_CONTENT_MIN_QUERY_LENGTH,
    staleTime: input.staleTime ?? DEFAULT_SEARCH_CONTENT_STALE_TIME,
    placeholderData: (previous) => previous ?? EMPTY_SEARCH_CONTENT_RESULT,
    ...EXPENSIVE_READ_RETRY_OPTIONS,
  });
}
