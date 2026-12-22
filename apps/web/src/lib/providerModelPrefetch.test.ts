// FILE: providerModelPrefetch.test.ts
// Purpose: Verifies new-thread model prefetch resolves providers/cwds, hits the
//          same React Query keys ChatView uses, warms every visible provider,
//          and gates OpenCode to explicit intent.
// Layer: Web lib tests

import { DEFAULT_SERVER_SETTINGS } from "@saint/contracts";
import type {
  NativeApi,
  ProviderInstanceId,
  ProviderKind,
  ServerProviderStatus,
} from "@saint/contracts";
import { QueryClient } from "@tanstack/react-query";
import { afterEach, describe, expect, it, vi } from "vitest";

import {
  NEW_THREAD_MODEL_PREFETCH_GC_TIME_MS,
  NEW_THREAD_MODEL_PREFETCH_PROVIDERS,
  prefetchModelsForNewThread,
  providerModelsPrefetchQueryOptions,
  resolveNewThreadModelPrefetchCwd,
  type ProviderModelPrefetchSettings,
} from "./providerModelPrefetch";
import { providerDiscoveryQueryKeys as rawProviderDiscoveryQueryKeys } from "./providerDiscoveryReactQuery";
import * as nativeApi from "../nativeApi";

const providerDiscoveryQueryKeys = {
  ...rawProviderDiscoveryQueryKeys,
  models: (
    provider: ProviderKind,
    binaryPath: string | null,
    cwd: string | null,
    homePath: string | null = null,
    shadowHomePath: string | null = null,
    accountId: string | null = null,
    instanceId: ProviderInstanceId = provider,
  ) =>
    rawProviderDiscoveryQueryKeys.models(
      provider,
      binaryPath,
      cwd,
      homePath,
      shadowHomePath,
      accountId,
      instanceId,
    ),
};

afterEach(() => {
  vi.restoreAllMocks();
});

function makeSettings(
  overrides: Partial<ProviderModelPrefetchSettings> = {},
): ProviderModelPrefetchSettings {
  return {
    defaultProvider: "codex",
    claudeBinaryPath: "",
    antigravityBinaryPath: "",
    openCodeBinaryPath: "",
    ...overrides,
  };
}

function makeStatus(provider: ProviderKind, available: boolean): ServerProviderStatus {
  return {
    provider,
    instanceId: provider,
    driver: provider,
    available,
    status: available ? "ready" : "error",
    authStatus: "authenticated",
    checkedAt: "2026-08-13T10:00:00.000Z",
    message: available ? undefined : `${provider} is not installed on this machine.`,
  };
}

function availableStatuses(unavailable: ReadonlyArray<ProviderKind>): ServerProviderStatus[] {
  return NEW_THREAD_MODEL_PREFETCH_PROVIDERS.map((provider) =>
    makeStatus(provider, !unavailable.includes(provider)),
  );
}

function modelKeysFromCalls(prefetchQuery: { mock: { calls: unknown[][] } }): unknown[][] {
  return prefetchQuery.mock.calls
    .map((call) => (call[0] as { queryKey?: unknown[] }).queryKey ?? [])
    .filter((key) => key[0] === "provider-discovery" && key[1] === "models");
}

describe("resolveNewThreadModelPrefetchCwd", () => {
  it("prefers draft worktree, then project cwd, then server cwd", () => {
    expect(
      resolveNewThreadModelPrefetchCwd({
        draftWorktreePath: "/tmp/worktree",
        projectCwd: "/tmp/project",
        serverCwd: "/tmp/server",
      }),
    ).toBe("/tmp/worktree");

    expect(
      resolveNewThreadModelPrefetchCwd({
        draftWorktreePath: null,
        projectCwd: "/tmp/project",
        serverCwd: "/tmp/server",
      }),
    ).toBe("/tmp/project");

    expect(
      resolveNewThreadModelPrefetchCwd({
        projectCwd: null,
        serverCwd: "/tmp/server",
      }),
    ).toBe("/tmp/server");
  });

  it("mirrors buildDraftThreadContextPatch: explicit worktree > fresh > local > draft", () => {
    const base = {
      draftWorktreePath: "/draft-wt",
      projectCwd: "/project",
      serverCwd: "/server",
    };
    const cases: Array<{
      input: Parameters<typeof resolveNewThreadModelPrefetchCwd>[0];
      expected: string | null;
    }> = [
      {
        input: { ...base, worktreePath: "/explicit", hasExplicitWorktreePath: true },
        expected: "/explicit",
      },
      {
        input: { ...base, worktreePath: null, hasExplicitWorktreePath: true },
        expected: "/project",
      },
      { input: { ...base, fresh: true }, expected: "/project" },
      { input: { ...base, envMode: "local" }, expected: "/project" },
      { input: { ...base, envMode: "worktree" }, expected: "/draft-wt" },
      {
        input: {
          ...base,
          worktreePath: "/explicit",
          hasExplicitWorktreePath: true,
          fresh: true,
          envMode: "local",
        },
        expected: "/explicit",
      },
    ];
    for (const { input, expected } of cases) {
      expect(resolveNewThreadModelPrefetchCwd(input)).toBe(expected);
    }
  });
});

describe("providerModelsPrefetchQueryOptions", () => {
  it("matches ChatView cache keys for cwd-scoped and binary-scoped providers", () => {
    const settings = makeSettings({
      claudeBinaryPath: "/bin/claude",
      antigravityBinaryPath: "/bin/antigravity",
      openCodeBinaryPath: "/bin/opencode",
    });

    expect(
      providerModelsPrefetchQueryOptions({ provider: "claudeAgent", settings }).queryKey,
    ).toEqual(providerDiscoveryQueryKeys.models("claudeAgent", "/bin/claude", null));

    expect(
      providerModelsPrefetchQueryOptions({ provider: "opencode", settings, cwd: "/tmp/project" })
        .queryKey,
    ).toEqual(providerDiscoveryQueryKeys.models("opencode", "/bin/opencode", "/tmp/project"));

    expect(providerModelsPrefetchQueryOptions({ provider: "codex", settings }).queryKey).toEqual(
      providerDiscoveryQueryKeys.models("codex", null, null),
    );
  });

  it("uses the selected instance identity and config without inheriting default-driver paths", () => {
    const settings = makeSettings({
      providerInstances: {
        opencode_work: {
          driver: "opencode",
          displayName: "OpenCode Work",
          config: {
            binaryPath: "/bin/work-opencode",
          },
        },
      },
    });

    expect(
      providerModelsPrefetchQueryOptions({
        provider: "opencode",
        instanceId: "opencode_work",
        settings,
      }).queryKey,
    ).toEqual(
      providerDiscoveryQueryKeys.models(
        "opencode",
        "/bin/work-opencode",
        null,
        null,
        null,
        null,
        "opencode_work",
      ),
    );
  });
});

describe("prefetchModelsForNewThread", () => {
  it("warms every provider, selected provider first", async () => {
    const queryClient = new QueryClient();
    const cancelQueries = vi.spyOn(queryClient, "cancelQueries");
    const prefetchQuery = vi.spyOn(queryClient, "prefetchQuery").mockResolvedValue(undefined);

    prefetchModelsForNewThread(queryClient, {
      settings: makeSettings(),
      projectCwd: "/tmp/project",
      projectDefaultProvider: "opencode",
    });

    const modelKeys = prefetchQuery.mock.calls
      .map((call) => call[0].queryKey)
      .filter((key) => key[0] === "provider-discovery" && key[1] === "models");
    expect(modelKeys[0]).toEqual(
      providerDiscoveryQueryKeys.models("opencode", null, "/tmp/project"),
    );
    // Warm results stay fresh for 30 minutes, so repeated hovers do not re-probe.
    expect(prefetchQuery.mock.calls[0]?.[0].staleTime).toBe(30 * 60_000);
    expect(modelKeys).toHaveLength(NEW_THREAD_MODEL_PREFETCH_PROVIDERS.length);
    expect(modelKeys).toContainEqual(providerDiscoveryQueryKeys.models("claudeAgent", null, null));
    expect(cancelQueries).toHaveBeenCalledWith({
      queryKey: providerDiscoveryQueryKeys.modelsAll,
      type: "inactive",
      predicate: expect.any(Function),
    });
    const cancelFilters = cancelQueries.mock.calls[0]?.[0];
    if (!cancelFilters?.predicate) {
      throw new Error("Expected stale model prefetch cancellation predicate.");
    }
    const shouldCancel = cancelFilters.predicate as (query: {
      queryKey: readonly unknown[];
    }) => boolean;
    expect(
      shouldCancel({
        queryKey: providerDiscoveryQueryKeys.models("opencode", null, "/tmp/project"),
      }),
    ).toBe(false);
    expect(
      shouldCancel({
        queryKey: providerDiscoveryQueryKeys.models("opencode", null, "/tmp/stale"),
      }),
    ).toBe(true);
    expect(cancelQueries.mock.invocationCallOrder[0] ?? Number.POSITIVE_INFINITY).toBeLessThan(
      prefetchQuery.mock.invocationCallOrder[0] ?? Number.NEGATIVE_INFINITY,
    );
  });

  it("skips hidden and disabled providers", async () => {
    const queryClient = new QueryClient();
    const prefetchQuery = vi.spyOn(queryClient, "prefetchQuery").mockResolvedValue(undefined);

    prefetchModelsForNewThread(queryClient, {
      settings: makeSettings(),
      serverSettings: {
        ...DEFAULT_SERVER_SETTINGS,
        providers: {
          ...DEFAULT_SERVER_SETTINGS.providers,
          opencode: { ...DEFAULT_SERVER_SETTINGS.providers.opencode, enabled: false },
        },
      },
      hiddenProviders: ["antigravity"],
      projectCwd: "/tmp/project",
    });

    const modelKeys = prefetchQuery.mock.calls
      .map((call) => call[0].queryKey)
      .filter((key) => key[0] === "provider-discovery" && key[1] === "models");
    expect(modelKeys).toHaveLength(2);
    expect(modelKeys).not.toContainEqual(
      providerDiscoveryQueryKeys.models("antigravity", null, "/tmp/project"),
    );
    expect(modelKeys).not.toContainEqual(
      providerDiscoveryQueryKeys.models("opencode", null, "/tmp/project"),
    );
  });
});

describe("prefetchModelsForNewThread — new-thread options key parity", () => {
  it("warms the prepared worktree cwd for the PR-handoff shape (worktreePath + fresh + local)", async () => {
    // PullRequestDetailPanel passes { worktreePath, envMode, fresh: true }; the
    // prepared worktree must win over the stored draft and envMode "local" clearing.
    const queryClient = new QueryClient();
    const prefetchQuery = vi.spyOn(queryClient, "prefetchQuery").mockResolvedValue(undefined);

    prefetchModelsForNewThread(queryClient, {
      settings: makeSettings({ openCodeBinaryPath: "/bin/opencode" }),
      projectCwd: "/project",
      draftWorktreePath: "/old-draft-wt",
      worktreePath: "/prepared-wt",
      hasExplicitWorktreePath: true,
      fresh: true,
      envMode: "local",
    });

    const modelKeys = modelKeysFromCalls(prefetchQuery);
    expect(modelKeys).toContainEqual(
      providerDiscoveryQueryKeys.models("opencode", "/bin/opencode", "/prepared-wt"),
    );
    expect(modelKeys).not.toContainEqual(
      providerDiscoveryQueryKeys.models("opencode", "/bin/opencode", "/old-draft-wt"),
    );
  });
});

describe("prefetchModelsForNewThread — availability parity (#652)", () => {
  it("skips confirmed-unavailable providers only when reconciled, and mirrors ChatView's preference", async () => {
    const queryClient = new QueryClient();
    const prefetchQuery = vi.spyOn(queryClient, "prefetchQuery").mockResolvedValue(undefined);

    // Reconciled + confirmed-unavailable OpenCode → skipped (4 - 1 = 3).
    prefetchModelsForNewThread(queryClient, {
      settings: makeSettings(),
      providerStatuses: availableStatuses(["opencode"]),
      statusesReconciled: true,
      projectCwd: "/tmp/project",
    });
    let modelKeys = modelKeysFromCalls(prefetchQuery);
    expect(modelKeys).toHaveLength(3);
    expect(modelKeys).not.toContainEqual(
      providerDiscoveryQueryKeys.models("opencode", null, "/tmp/project"),
    );

    // Unreconciled → safe default: warm everything (4), even confirmed-unavailable.
    prefetchQuery.mockClear();
    prefetchModelsForNewThread(queryClient, {
      settings: makeSettings(),
      providerStatuses: availableStatuses(["opencode"]),
      statusesReconciled: false,
      projectCwd: "/tmp/project",
    });
    modelKeys = modelKeysFromCalls(prefetchQuery);
    expect(modelKeys).toHaveLength(4);

    // Preferred provider unavailable → warm leads with ChatView's swap target (codex).
    prefetchQuery.mockClear();
    prefetchModelsForNewThread(queryClient, {
      settings: makeSettings({ defaultProvider: "opencode" }),
      providerStatuses: availableStatuses(["opencode"]),
      statusesReconciled: true,
      projectCwd: "/tmp/project",
    });
    modelKeys = modelKeysFromCalls(prefetchQuery);
    expect(modelKeys[0]).toEqual(providerDiscoveryQueryKeys.models("codex", null, null));

    // Disabled beats selected (useProviderModelCatalog short-circuit parity).
    prefetchQuery.mockClear();
    prefetchModelsForNewThread(queryClient, {
      settings: makeSettings(),
      serverSettings: {
        ...DEFAULT_SERVER_SETTINGS,
        providers: {
          ...DEFAULT_SERVER_SETTINGS.providers,
          opencode: { ...DEFAULT_SERVER_SETTINGS.providers.opencode, enabled: false },
        },
      },
      providerOverride: "opencode",
      providerStatuses: availableStatuses([]),
      statusesReconciled: true,
      projectCwd: "/tmp/project",
    });
    modelKeys = modelKeysFromCalls(prefetchQuery);
    expect(modelKeys).not.toContainEqual(
      providerDiscoveryQueryKeys.models("opencode", null, "/tmp/project"),
    );

    // Selected but unavailable → still warmed (ChatView discovers it on mount).
    prefetchQuery.mockClear();
    prefetchModelsForNewThread(queryClient, {
      settings: makeSettings(),
      providerOverride: "opencode",
      providerStatuses: availableStatuses(NEW_THREAD_MODEL_PREFETCH_PROVIDERS),
      statusesReconciled: true,
      projectCwd: "/tmp/project",
    });
    modelKeys = modelKeysFromCalls(prefetchQuery);
    expect(modelKeys).toHaveLength(1);
  });
});

describe("prefetchModelsForNewThread — warm-option invariants", () => {
  it("warms every startup catalog once after exhausted transport admission", async () => {
    const capacity = Object.assign(new Error("Capacity exhausted"), {
      code: "RPC_EXPENSIVE_READ_CAPACITY_EXCEEDED",
      retryable: true,
      retryAfterMs: 250,
    });
    const listModels = vi.fn().mockRejectedValue(capacity);
    vi.spyOn(nativeApi, "ensureLocalNativeApi").mockReturnValue({
      provider: {
        listModels,
        listAgents: vi.fn().mockResolvedValue({ agents: [], source: "unsupported", cached: false }),
        getComposerCapabilities: vi.fn().mockResolvedValue({}),
      },
    } as unknown as NativeApi);
    const client = new QueryClient({ defaultOptions: { queries: { retryDelay: 0 } } });
    prefetchModelsForNewThread(client, { settings: makeSettings(), projectCwd: "/tmp/project" });
    await vi.waitFor(() => expect(client.isFetching()).toBe(0));
    expect(listModels).toHaveBeenCalledTimes(4);
    expect(new Set(listModels.mock.calls.map(([input]) => input.provider)).size).toBe(4);
    client.clear();
  });

  it("preserves model retry policies while keeping ancillary warming fail-fast", async () => {
    const queryClient = new QueryClient();
    const prefetchQuery = vi.spyOn(queryClient, "prefetchQuery").mockResolvedValue(undefined);

    prefetchModelsForNewThread(queryClient, {
      settings: makeSettings(),
      projectCwd: "/tmp/project",
    });

    const calls = prefetchQuery.mock.calls.map((call) => call[0]);
    // 4 models + 4 capabilities + 3 agents (claudeAgent, codex, opencode).
    expect(calls).toHaveLength(4 + 4 + 3);
    for (const options of calls) {
      expect(options.gcTime).toBe(NEW_THREAD_MODEL_PREFETCH_GC_TIME_MS);
    }
    const modelCalls = calls.filter((options) => options.queryKey[1] === "models");
    expect(modelCalls.find((options) => options.queryKey[2] === "codex")?.retry).toBe(0);
    expect(modelCalls.find((options) => options.queryKey[2] === "claudeAgent")?.retry).toBe(0);
    for (const options of modelCalls.filter(
      (options) => options.queryKey[2] !== "codex" && options.queryKey[2] !== "claudeAgent",
    )) {
      expect(typeof options.retry).toBe("function");
      const retry = options.retry as (count: number, error: Error) => boolean;
      const error = new Error("Discovery unavailable");
      expect(retry(0, error)).toBe(true);
      expect(retry(3, error)).toBe(false);
      expect(retry(0, Object.assign(error, { code: "RPC_EXPENSIVE_READ_CAPACITY_EXCEEDED" }))).toBe(
        false,
      );
    }
    for (const options of calls.filter((options) => options.queryKey[1] !== "models")) {
      expect(options.retry).toBe(0);
    }
    const capabilityKeys = calls
      .map((options) => options.queryKey)
      .filter((key) => key[1] === "composer-capabilities");
    expect(capabilityKeys).toHaveLength(NEW_THREAD_MODEL_PREFETCH_PROVIDERS.length);
  });
});
