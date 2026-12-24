import type { HostId } from "@saint/shared/hostId";
import { QueryClient } from "@tanstack/react-query";
import { beforeEach, expect, it, vi } from "vitest";

const calls = vi.hoisted(() => ({ local: vi.fn(), host: vi.fn(), connected: { current: true } }));
vi.mock("~/nativeApi", () => ({
  ensureLocalNativeApi: () => ({ githubInbox: { list: calls.local } }),
}));
vi.mock("~/hosts/hostApi", () => ({
  apiFor: () => (calls.connected.current ? { githubInbox: { list: calls.host } } : undefined),
}));

import { githubInboxListQueryOptions, githubInboxQueryKeys } from "./githubInboxQueryOptions";

const HOST = "ssh:build-box" as HostId;

beforeEach(() => {
  calls.local.mockReset().mockResolvedValue({ items: ["local"] });
  calls.host.mockReset().mockResolvedValue({ items: ["host"] });
  calls.connected.current = true;
});

it("reads a host's list from that host and caches it beside this computer's", async () => {
  const client = new QueryClient();
  await client.fetchQuery(githubInboxListQueryOptions("open"));
  await client.fetchQuery(githubInboxListQueryOptions("open", "created", HOST));
  expect(calls.local).toHaveBeenCalledOnce();
  expect(calls.host).toHaveBeenCalledOnce();
  expect(client.getQueryData(githubInboxQueryKeys.list("open"))).toEqual({ items: ["local"] });
  // Invalidating a state's lists reaches both.
  expect(
    client.getQueriesData({ queryKey: githubInboxQueryKeys.lists("open") }).map(([, data]) => data),
  ).toEqual([{ items: ["local"] }, { items: ["host"] }]);
});

it("never falls back to this computer when the host is gone", async () => {
  calls.connected.current = false;
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  await expect(
    client.fetchQuery(githubInboxListQueryOptions("open", "created", HOST)),
  ).rejects.toThrow("This host is not connected.");
  expect(calls.local).not.toHaveBeenCalled();
});
