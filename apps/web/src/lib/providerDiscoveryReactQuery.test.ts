// FILE: providerDiscoveryReactQuery.test.ts
// Purpose: Locks provider model discovery query semantics — admission, retry policy,
//          stale-catalog preservation, and initial-vs-background pending (#103).
// Layer: Web data fetching tests

import type { NativeApi, ProviderListAgentsResult } from "@saint/contracts";
import { hashKey, QueryClient } from "@tanstack/react-query";
import { afterEach, describe, expect, it, vi } from "vitest";

import {
  isInitialModelDiscoveryPending,
  prioritizeProviderModelDiscovery,
  providerAgentsQueryOptions,
  providerCommandsQueryOptions,
  providerDiscoveryQueryKeys,
  providerModelsQueryOptions,
} from "./providerDiscoveryReactQuery";
import * as nativeApi from "../nativeApi";

function mockListModels(listModels: ReturnType<typeof vi.fn>) {
  vi.spyOn(nativeApi, "ensureLocalNativeApi").mockReturnValue({
    provider: { listModels },
  } as unknown as NativeApi);
  return listModels;
}

afterEach(() => {
  vi.restoreAllMocks();
});

describe("isInitialModelDiscoveryPending", () => {
  it("is pending only for the first fetch (loading or placeholder fetch)", () => {
    expect(
      isInitialModelDiscoveryPending({
        isLoading: true,
        isFetching: true,
        isPlaceholderData: true,
      }),
    ).toBe(true);
    expect(
      isInitialModelDiscoveryPending({
        isLoading: false,
        isFetching: true,
        isPlaceholderData: true,
      }),
    ).toBe(true);
    // Settled catalog + background refetch must not blank the picker (#103).
    expect(
      isInitialModelDiscoveryPending({
        isLoading: false,
        isFetching: true,
        isPlaceholderData: false,
      }),
    ).toBe(false);
    expect(
      isInitialModelDiscoveryPending({
        isLoading: false,
        isFetching: false,
        isPlaceholderData: false,
      }),
    ).toBe(false);
  });
});

describe("providerModelsQueryOptions", () => {
  it.each(["codex", "claudeAgent"] as const)(
    "does not multiply exhausted transport capacity retries for %s",
    async (provider) => {
      const capacity = Object.assign(
        new Error("WebSocket expensive-read request capacity exceeded."),
        {
          code: "RPC_EXPENSIVE_READ_CAPACITY_EXCEEDED",
          retryable: true,
          retryAfterMs: 250,
        },
      );
      const listModels = mockListModels(vi.fn().mockRejectedValue(capacity));
      const client = new QueryClient();
      const options = { ...providerModelsQueryOptions({ provider }), retryDelay: 0 };
      const previous = {
        models: [{ slug: "auto", name: "Auto" }],
        source: "runtime",
        cached: false,
      };
      client.setQueryData(options.queryKey, previous);
      await expect(client.fetchQuery({ ...options, staleTime: 0 })).rejects.toBe(capacity);
      expect(listModels).toHaveBeenCalledTimes(1);
      expect(client.getQueryData(options.queryKey)).toEqual(previous);
      client.clear();
    },
  );

  it.each([["codex", 4]] as const)(
    "preserves ordinary discovery attempts for %s",
    async (provider, attempts) => {
      const listModels = mockListModels(
        vi.fn().mockRejectedValue(new Error("Discovery unavailable")),
      );
      const client = new QueryClient();
      await expect(
        client.fetchQuery({ ...providerModelsQueryOptions({ provider }), retryDelay: 0 }),
      ).rejects.toThrow("Discovery unavailable");
      expect(listModels).toHaveBeenCalledTimes(attempts);
      client.clear();
    },
  );

  it("serializes different provider catalogs before they reach native admission", async () => {
    let activeDiscoveries = 0;
    let maxActiveDiscoveries = 0;
    const releases: Array<() => void> = [];
    const listModels = mockListModels(
      vi.fn().mockImplementation(async ({ provider }: { provider: string }) => {
        activeDiscoveries += 1;
        maxActiveDiscoveries = Math.max(maxActiveDiscoveries, activeDiscoveries);
        await new Promise<void>((resolve) => releases.push(resolve));
        activeDiscoveries -= 1;
        return {
          models: [{ slug: `${provider}-dynamic`, name: `${provider} dynamic` }],
          source: `${provider}.dynamic`,
          cached: false,
        };
      }),
    );
    const queryClient = new QueryClient();
    const requests = (["opencode", "codex", "antigravity"] as const).map((provider) =>
      queryClient.fetchQuery(providerModelsQueryOptions({ provider })),
    );

    await vi.waitFor(() => expect(listModels).toHaveBeenCalledTimes(1));
    releases.shift()?.();
    await vi.waitFor(() => expect(listModels).toHaveBeenCalledTimes(2));
    releases.shift()?.();
    await vi.waitFor(() => expect(listModels).toHaveBeenCalledTimes(3));
    releases.shift()?.();
    await Promise.all(requests);

    expect(maxActiveDiscoveries).toBe(1);
  });

  it("keeps every active pane selection ahead of speculative prefetch", async () => {
    let releaseCurrent: (() => void) | undefined;
    const listModels = mockListModels(
      vi.fn().mockImplementation(
        ({ provider }: { provider: string }) =>
          new Promise((resolve) => {
            releaseCurrent = () =>
              resolve({
                models: [{ slug: `${provider}-dynamic`, name: `${provider} dynamic` }],
                source: `${provider}.dynamic`,
                cached: false,
              });
          }),
      ),
    );
    const queryClient = new QueryClient();
    const activeOptions = providerModelsQueryOptions({ provider: "claudeAgent" });
    const firstPaneOptions = providerModelsQueryOptions({ provider: "antigravity" });
    const secondPaneOptions = providerModelsQueryOptions({ provider: "opencode" });
    const hoverOptions = providerModelsQueryOptions({ provider: "codex" });
    const requests = [
      queryClient.fetchQuery(activeOptions),
      queryClient.fetchQuery(firstPaneOptions),
      queryClient.fetchQuery(secondPaneOptions),
      queryClient.fetchQuery(hoverOptions),
    ];

    await vi.waitFor(() => expect(listModels).toHaveBeenCalledTimes(1));
    const releaseFirstPane = prioritizeProviderModelDiscovery(firstPaneOptions.queryKey);
    const releaseSecondPane = prioritizeProviderModelDiscovery(secondPaneOptions.queryKey);
    prioritizeProviderModelDiscovery(hoverOptions.queryKey, "prefetch");
    releaseCurrent?.();
    await vi.waitFor(() => expect(listModels).toHaveBeenCalledTimes(2));
    expect(listModels.mock.calls[1]?.[0]).toMatchObject({ provider: "opencode" });
    releaseCurrent?.();
    await vi.waitFor(() => expect(listModels).toHaveBeenCalledTimes(3));
    expect(listModels.mock.calls[2]?.[0]).toMatchObject({ provider: "antigravity" });
    releaseCurrent?.();
    await vi.waitFor(() => expect(listModels).toHaveBeenCalledTimes(4));
    expect(listModels.mock.calls[3]?.[0]).toMatchObject({ provider: "codex" });
    releaseCurrent?.();
    await Promise.all(requests);
    releaseFirstPane?.();
    releaseSecondPane?.();
  });

  it.each([false, true])(
    "releases obsolete selections (all shared owners released: %s)",
    async (releaseAll) => {
      let releaseActive: (() => void) | undefined;
      const catalog = {
        models: [{ slug: "auto", name: "Auto" }],
        source: "runtime",
        cached: false,
      };
      const listModels = mockListModels(
        vi
          .fn()
          .mockImplementationOnce(
            () =>
              new Promise((resolve) => {
                releaseActive = () => resolve(catalog);
              }),
          )
          .mockResolvedValue(catalog),
      );
      const client = new QueryClient();
      const active = client.fetchQuery(providerModelsQueryOptions({ provider: "codex" }));
      await vi.waitFor(() => expect(releaseActive).toBeDefined());
      const abandoned = providerModelsQueryOptions({ provider: "opencode" });
      const shared = providerModelsQueryOptions({ provider: "antigravity" });
      const hover = providerModelsQueryOptions({ provider: "claudeAgent", priority: "prefetch" });
      const releaseAbandoned = prioritizeProviderModelDiscovery(abandoned.queryKey);
      const releaseSharedA = prioritizeProviderModelDiscovery(shared.queryKey);
      const releaseSharedB = prioritizeProviderModelDiscovery(shared.queryKey);
      // Ownership predates enqueue: a prefetch for the shared key still belongs
      // to the active pane even if its fetch options say background.
      const requests = [
        active,
        client.fetchQuery(abandoned),
        client.fetchQuery(shared),
        client.fetchQuery(hover),
      ];
      releaseAbandoned?.();
      releaseSharedA?.();
      if (releaseAll) releaseSharedB?.();
      releaseActive?.();
      await Promise.all(requests);
      expect(listModels.mock.calls.map(([input]) => input.provider)).toEqual(
        releaseAll
          ? ["codex", "claudeAgent", "opencode", "antigravity"]
          : ["codex", "antigravity", "claudeAgent", "opencode"],
      );
      releaseSharedB?.();
      client.clear();
    },
  );

  it("skips a queued catalog when its inactive prefetch is cancelled", async () => {
    let releaseFirst: (() => void) | undefined;
    const listModels = mockListModels(
      vi.fn().mockImplementation(
        ({ provider }: { provider: string }) =>
          new Promise((resolve) => {
            if (provider !== "opencode") {
              throw new Error(`Unexpected stale discovery for ${provider}`);
            }
            releaseFirst = () =>
              resolve({
                models: [{ slug: "opencode-dynamic", name: "OpenCode Dynamic" }],
                source: "opencode",
                cached: false,
              });
          }),
      ),
    );
    const queryClient = new QueryClient();
    const firstOptions = providerModelsQueryOptions({ provider: "opencode", cwd: "/first" });
    const staleOptions = providerModelsQueryOptions({ provider: "opencode", cwd: "/stale" });
    const firstRequest = queryClient.fetchQuery(firstOptions);

    await vi.waitFor(() => expect(listModels).toHaveBeenCalledTimes(1));
    const staleRequest = queryClient.fetchQuery(staleOptions).then(
      () => "resolved",
      () => "cancelled",
    );
    await vi.waitFor(() =>
      expect(queryClient.getQueryState(staleOptions.queryKey)?.fetchStatus).toBe("fetching"),
    );
    await queryClient.cancelQueries({ queryKey: staleOptions.queryKey, exact: true });
    releaseFirst?.();

    await expect(firstRequest).resolves.toMatchObject({ source: "opencode" });
    await expect(staleRequest).resolves.toBe("cancelled");
    expect(listModels).toHaveBeenCalledTimes(1);
  });

  it.each([["opencode", "opencode"]] as const)(
    "accepts an authoritative empty %s catalog from %s",
    async (provider, source) => {
      const listModels = mockListModels(
        vi.fn().mockResolvedValue({ models: [], source, cached: false }),
      );
      const options = { ...providerModelsQueryOptions({ provider }), retry: 0 };
      const queryClient = new QueryClient();

      await expect(queryClient.fetchQuery(options)).resolves.toEqual({
        models: [],
        source,
        cached: false,
      });
      expect(listModels).toHaveBeenCalledTimes(1);
    },
  );

  it("rejects an unexplained empty runtime catalog instead of caching it", async () => {
    const listModels = mockListModels(
      vi.fn().mockResolvedValue({ models: [], source: "antigravity.cli", cached: false }),
    );
    const options = { ...providerModelsQueryOptions({ provider: "antigravity" }), retry: 0 };
    const queryClient = new QueryClient();

    await expect(queryClient.fetchQuery(options)).rejects.toThrow(
      "antigravity model discovery returned no models",
    );
    expect(listModels).toHaveBeenCalledTimes(1);
    expect(queryClient.getQueryData(options.queryKey)).toBeUndefined();
  });

  it("caches runtime catalogs long enough to skip respawning provider CLIs", () => {
    // Server-side catalogs persist across restarts (30min fresh / 24h SWR), so
    // the client keeps a matching window.
    expect(providerModelsQueryOptions({ provider: "opencode" }).staleTime).toBe(15 * 60_000);
    expect(providerModelsQueryOptions({ provider: "codex" }).staleTime).toBe(15 * 60_000);
    expect(providerModelsQueryOptions({ provider: "opencode" }).gcTime).toBe(24 * 60 * 60_000);
  });

  it("preserves the cached catalog when a background refetch fails", async () => {
    const catalog = {
      models: [{ slug: "auto", name: "Auto" }],
      source: "opencode",
      cached: false,
    };
    const listModels = mockListModels(
      vi.fn().mockResolvedValueOnce(catalog).mockRejectedValue(new Error("opencode went away")),
    );
    const options = {
      ...providerModelsQueryOptions({ provider: "opencode", enabled: true }),
      retry: 0,
    };

    const queryClient = new QueryClient();
    await expect(queryClient.fetchQuery(options)).resolves.toEqual(catalog);
    await queryClient.refetchQueries({ queryKey: options.queryKey });

    expect(listModels).toHaveBeenCalledTimes(2);
    expect(queryClient.getQueryData(options.queryKey)).toEqual(catalog);
  });

  it.each(["codex", "claudeAgent"] as const)(
    "preserves a cached %s catalog when refresh returns a degraded fallback",
    async (provider) => {
      const catalog = {
        models: [{ slug: "custom-model", name: "Custom Model" }],
        source: "runtime",
        cached: false,
      };
      const degraded = {
        models: [{ slug: "sonnet", name: "Sonnet" }],
        source: "runtime.static",
        cached: false,
        error: "Provider temporarily failed",
      };
      const listModels = mockListModels(
        vi.fn().mockResolvedValueOnce(catalog).mockResolvedValueOnce(degraded),
      );
      const options = { ...providerModelsQueryOptions({ provider }), retry: 0 };
      const queryClient = new QueryClient();

      await expect(queryClient.fetchQuery(options)).resolves.toEqual(catalog);
      await queryClient.refetchQueries({ queryKey: options.queryKey });

      expect(listModels).toHaveBeenCalledTimes(2);
      expect(queryClient.getQueryData(options.queryKey)).toEqual(catalog);
      expect(queryClient.getQueryState(options.queryKey)?.error).toEqual(
        new Error("Provider temporarily failed"),
      );
      queryClient.clear();
    },
  );

  it("scopes providers by cwd in their query key", () => {
    const options = providerModelsQueryOptions({
      provider: "opencode",
      binaryPath: "/bin/opencode",
      cwd: "/some/project",
    });
    expect(options.queryKey).toEqual(
      providerDiscoveryQueryKeys.models("opencode", "/bin/opencode", "/some/project"),
    );
  });
});

describe("providerCommandsQueryOptions", () => {
  const keyFor = (provider: "claudeAgent" | "codex", threadId: string) =>
    hashKey(providerCommandsQueryOptions({ provider, cwd: "/repo", threadId }).queryKey);

  it("keys Claude commands per thread because a session fixes its Artifact opt-in", () => {
    expect(keyFor("claudeAgent", "thread-a")).not.toBe(keyFor("claudeAgent", "thread-b"));
  });

  it("shares other providers' commands across threads of a workspace", () => {
    expect(keyFor("codex", "thread-a")).toBe(keyFor("codex", "thread-b"));
  });
});

describe("providerAgentsQueryOptions", () => {
  it("recovers from pending discovery while retaining completed catalogs", async () => {
    const baseTime = Date.now();
    const now = vi.spyOn(Date, "now").mockReturnValue(baseTime);
    const pending = { agents: [], source: "pending", cached: false };
    const ready = {
      agents: [{ name: "code-reviewer", displayName: "Code Reviewer" }],
      source: "sdk",
      cached: true,
    };
    const listAgents = vi.fn().mockResolvedValueOnce(pending).mockResolvedValue(ready);
    vi.spyOn(nativeApi, "ensureLocalNativeApi").mockReturnValue({
      provider: { listAgents },
    } as unknown as NativeApi);
    const client = new QueryClient();
    const options = providerAgentsQueryOptions({ provider: "claudeAgent" });
    const refetchInterval = options.refetchInterval as (query: {
      state: { data: ProviderListAgentsResult };
    }) => number | false;
    expect(refetchInterval({ state: { data: pending } })).toBe(30_000);
    expect(refetchInterval({ state: { data: ready } })).toBe(false);
    expect(refetchInterval({ state: { data: { ...ready, agents: [] } } })).toBe(false);
    try {
      expect(await client.fetchQuery(options)).toEqual(pending);
      // The adapter completes supportedAgents() asynchronously. Reopening the
      // picker must be able to read that result instead of caching "pending".
      now.mockReturnValue(baseTime + 61_000);
      expect(await client.fetchQuery(options)).toEqual(ready);
      now.mockReturnValue(baseTime + 120_000);
      expect(await client.fetchQuery(options)).toEqual(ready);
      expect(listAgents).toHaveBeenCalledTimes(2);
    } finally {
      client.clear();
    }
  });
});
