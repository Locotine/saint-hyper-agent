import type { GitStatusResult, OrchestrationThreadPullRequest } from "@saint/contracts";
import { ProjectId, ThreadId } from "@saint/contracts";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { createElement, type ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";

import {
  collectUniqueStoredPrQueryTargets,
  resolveThreadPullRequestFallback,
  stabilizeThreadPullRequestMap,
  toThreadPullRequest,
  useThreadPullRequests,
  type ThreadPullRequest,
  type ThreadPullRequestSource,
} from "./useThreadPullRequests";

const staleOpenPullRequest: OrchestrationThreadPullRequest = {
  number: 841,
  title: "Previous branch pull request",
  url: "https://github.com/acme/saint/pull/841",
  baseBranch: "main",
  headBranch: "feat/previous-branch",
  state: "open",
  isDraft: false,
  mergeability: "mergeable",
  additions: 12,
  deletions: 4,
  changedFiles: 2,
};

describe("resolveThreadPullRequestFallback", () => {
  it("rejects a stale open PR for a dedicated worktree on another branch", () => {
    expect(
      resolveThreadPullRequestFallback({
        branch: "feat/current-branch",
        hasDedicatedWorktree: true,
        lastKnownPr: staleOpenPullRequest,
      }),
    ).toBeNull();
  });
});

describe("useThreadPullRequests requireLiveStatus", () => {
  const WORKTREE = "/tmp/wt-review";
  const PROJECT = ProjectId.makeUnsafe("project-1");
  const THREAD = ThreadId.makeUnsafe("thread-1");

  const openStoredPr: OrchestrationThreadPullRequest = {
    number: 42,
    title: "Open PR",
    url: "https://github.com/acme/repo/pull/42",
    baseBranch: "main",
    headBranch: "feat/x",
    state: "open",
    isDraft: false,
    mergeability: "mergeable",
    additions: 3,
    deletions: 1,
    changedFiles: 2,
  };

  const liveStatusOnBranch: GitStatusResult = {
    branch: "feat/x",
    hasWorkingTreeChanges: false,
    workingTree: { files: [], insertions: 0, deletions: 0 },
    hasUpstream: true,
    upstreamBranch: "origin/feat/x",
    aheadCount: 0,
    behindCount: 0,
    pr: null,
  };

  const threadSource = (
    overrides: Partial<ThreadPullRequestSource> = {},
  ): ThreadPullRequestSource => ({
    id: THREAD,
    projectId: PROJECT,
    branch: "feat/x",
    envMode: "worktree",
    worktreePath: WORKTREE,
    lastKnownPr: openStoredPr,
    ...overrides,
  });

  function readPullRequestMap(input: {
    threads: readonly ThreadPullRequestSource[];
    requireLiveStatus?: boolean;
    seed?: (queryClient: QueryClient) => void;
  }): ReadonlyMap<ThreadId, ThreadPullRequest> {
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    input.seed?.(queryClient);
    const captured: { current: ReadonlyMap<ThreadId, ThreadPullRequest> | null } = {
      current: null,
    };
    function Probe(): ReactNode {
      captured.current = useThreadPullRequests({
        threads: input.threads,
        projectCwdById: new Map([[PROJECT, "/tmp/project"]]),
        ...(input.requireLiveStatus !== undefined
          ? { requireLiveStatus: input.requireLiveStatus }
          : {}),
      });
      return null;
    }
    renderToStaticMarkup(
      createElement(QueryClientProvider, { client: queryClient }, createElement(Probe)),
    );
    if (!captured.current) {
      throw new Error("Thread pull request probe did not render.");
    }
    return captured.current;
  }

  it("omits a thread whose live status has not resolved, persisted PR or not", () => {
    const map = readPullRequestMap({
      threads: [threadSource()],
      requireLiveStatus: true,
    });
    expect(map.has(THREAD)).toBe(false);
  });

  it("keeps the persisted fallback when requireLiveStatus is off", () => {
    const map = readPullRequestMap({ threads: [threadSource()] });
    expect(map.get(THREAD)?.number).toBe(42);
  });

  it("does not treat an unresolved stored-PR lookup as live confirmation", () => {
    const map = readPullRequestMap({
      threads: [threadSource()],
      requireLiveStatus: true,
      seed: (queryClient) => {
        queryClient.setQueryData(["git", "status", WORKTREE], liveStatusOnBranch);
      },
    });
    // Status resolved without a live PR and the stored-PR query has not
    // returned: the raw lastKnownPr must not badge the thread.
    expect(map.get(THREAD)).toBeNull();
  });

  it("surfaces a stored PR once the live resolve query returns it", () => {
    const map = readPullRequestMap({
      threads: [threadSource()],
      requireLiveStatus: true,
      seed: (queryClient) => {
        queryClient.setQueryData(["git", "status", WORKTREE], liveStatusOnBranch);
        queryClient.setQueryData(["git", "pull-request", WORKTREE, openStoredPr.url], {
          pullRequest: openStoredPr,
        });
      },
    });
    expect(map.get(THREAD)?.number).toBe(42);
  });

  it("deduplicates stored PR query targets by (cwd, url) and skips merged PRs when requireLiveStatus is off", () => {
    const mergedPr: OrchestrationThreadPullRequest = {
      ...openStoredPr,
      number: 99,
      url: "https://github.com/acme/repo/pull/99",
      state: "merged",
    };
    const targets = [
      { cwd: "/tmp/repo", lastKnownPr: openStoredPr },
      { cwd: "/tmp/repo", lastKnownPr: { ...openStoredPr } },
      { cwd: "/tmp/repo", lastKnownPr: mergedPr },
      { cwd: "/tmp/other-repo", lastKnownPr: openStoredPr },
    ];

    expect(collectUniqueStoredPrQueryTargets(targets, false)).toEqual([
      { key: `/tmp/repo\0${openStoredPr.url}`, cwd: "/tmp/repo", url: openStoredPr.url },
      {
        key: `/tmp/other-repo\0${openStoredPr.url}`,
        cwd: "/tmp/other-repo",
        url: openStoredPr.url,
      },
    ]);

    // When requireLiveStatus is true, merged PRs still stay eligible for live confirmation.
    expect(collectUniqueStoredPrQueryTargets(targets, true)).toHaveLength(3);

    // Merged PR still resolves from persisted fallback when requireLiveStatus is off.
    const mergedMap = readPullRequestMap({
      threads: [threadSource({ lastKnownPr: mergedPr, worktreePath: null, envMode: "local" })],
      requireLiveStatus: false,
    });
    expect(mergedMap.get(THREAD)?.state).toBe("merged");
    expect(mergedMap.get(THREAD)?.number).toBe(99);
  });

  it("stabilizes the PR Map and unchanged per-thread entries across identical recomputations", () => {
    const threadA = ThreadId.makeUnsafe("thread-a");
    const threadB = ThreadId.makeUnsafe("thread-b");
    const prA = toThreadPullRequest(openStoredPr);
    const prB = toThreadPullRequest({
      ...openStoredPr,
      number: 43,
      url: "https://github.com/acme/repo/pull/43",
    });

    const first = stabilizeThreadPullRequestMap(
      new Map(),
      new Map<ThreadId, ThreadPullRequest>([
        [threadA, prA],
        [threadB, prB],
      ]),
    );
    // Fresh equivalent objects keep the exact previous Map reference.
    const second = stabilizeThreadPullRequestMap(
      first,
      new Map<ThreadId, ThreadPullRequest>([
        [threadA, toThreadPullRequest(openStoredPr)],
        [
          threadB,
          toThreadPullRequest({
            ...openStoredPr,
            number: 43,
            url: "https://github.com/acme/repo/pull/43",
          }),
        ],
      ]),
    );
    expect(second).toBe(first);

    // When only threadB changes, threadA keeps its exact previous PR object reference.
    const updatedPrB = toThreadPullRequest({
      ...openStoredPr,
      number: 43,
      url: "https://github.com/acme/repo/pull/43",
      state: "merged",
    });
    const third = stabilizeThreadPullRequestMap(
      first,
      new Map<ThreadId, ThreadPullRequest>([
        [threadA, toThreadPullRequest(openStoredPr)],
        [threadB, updatedPrB],
      ]),
    );
    expect(third).not.toBe(first);
    expect(third.get(threadA)).toBe(first.get(threadA));
    expect(third.get(threadB)?.state).toBe("merged");
  });
});
