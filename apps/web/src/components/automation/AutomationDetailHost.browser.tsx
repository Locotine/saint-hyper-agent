// FILE: AutomationDetailHost.browser.tsx
// Purpose: The automation page opened for a connected host reads, changes and follows that host's
//          automation, and never falls back to this computer's.
// Layer: Vitest browser tests

import "../../index.css";

import type {
  AutomationDefinition,
  AutomationListResult,
  AutomationStreamEvent,
} from "@saint/contracts";
import { LOCAL_HOST_ID, sshHostId } from "@saint/shared/hostId";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
  Outlet,
  RouterProvider,
  type AnyRoute,
} from "@tanstack/react-router";
import { beforeEach, expect, it, vi } from "vitest";
import { page } from "vitest/browser";
import { render } from "vitest-browser-react";

const fixture = vi.hoisted(() => {
  const server = () => ({
    list: vi.fn(),
    getMemory: vi.fn(async () => null),
    update: vi.fn(),
    delete: vi.fn(async () => ({})),
    runNow: vi.fn(),
    cancelRun: vi.fn(async () => ({})),
    listeners: new Set<(event: unknown) => void>(),
  });
  const local = server();
  const remote = server();
  const api = (automation: ReturnType<typeof server>) => ({
    automation: {
      ...automation,
      onEvent: (listener: (event: unknown) => void) => {
        automation.listeners.add(listener);
        return () => automation.listeners.delete(listener);
      },
    },
    dialogs: { confirm: async () => true },
    server: {
      getConfig: async () => ({ providers: [], cwd: "/srv" }),
      getSettings: () => new Promise(() => {}),
    },
  });
  return { local, remote, localApi: api(local), remoteApi: api(remote), navigate: vi.fn() };
});

vi.mock("@tanstack/react-router", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tanstack/react-router")>()),
  useNavigate: () => fixture.navigate,
}));
vi.mock("~/nativeApi", async (importOriginal) => ({
  ...(await importOriginal<typeof import("~/nativeApi")>()),
  readLocalNativeApi: () => fixture.localApi,
  ensureLocalNativeApi: () => fixture.localApi,
}));
vi.mock("~/hosts/hostApi", () => ({
  apiFor: (hostId: string) => (hostId === "local" ? fixture.localApi : fixture.remoteApi),
}));
vi.mock("~/components/RouteInsetSurface", () => ({
  RouteInsetSurface: ({ children }: { children: import("react").ReactNode }) => (
    <div>{children}</div>
  ),
}));
vi.mock("~/components/RouteSurface", () => ({
  RouteSurfaceHeader: ({ children }: { children: import("react").ReactNode }) => (
    <header>{children}</header>
  ),
}));
vi.mock("~/hooks/useDesktopTopBarGutter", () => ({
  useDesktopTopBarWindowControlsGutterClassName: () => "",
}));

import { hostStores } from "~/hosts/hostStores";
import { Route as automationRoute } from "~/routes/_chat.automations.$automationId";
import { makeThread } from "~/storeTestFixtures";

const hostId = sshHostId("a1b2c3d4");

function definition(name: string): AutomationDefinition {
  return {
    id: "automation-1",
    name,
    prompt: "Check it",
    projectId: "project-1",
    sourceThreadId: "thread-1",
    targetThreadId: null,
    mode: "standalone",
    schedule: { type: "interval", everySeconds: 3600 },
    enabled: true,
    modelSelection: { provider: "claudeAgent", model: "sonnet" },
    runtimeMode: "approval-required",
    worktreeMode: "worktree",
    acknowledgedRisks: [],
    maxIterations: null,
    updatedAt: "2026-12-22T12:00:00.000Z",
    createdAt: "2026-12-22T12:00:00.000Z",
  } as unknown as AutomationDefinition;
}

const list = (name: string): AutomationListResult => ({
  definitions: [definition(name)],
  runs: [],
  memories: [],
});

async function open(search = `?host=${encodeURIComponent(hostId)}`) {
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const root = createRootRoute();
  const chat = createRoute({ getParentRoute: () => root, id: "_chat", component: Outlet });
  const detail = (automationRoute as unknown as AnyRoute).update({
    id: "/automations/$automationId",
    path: "/automations/$automationId",
    getParentRoute: () => chat,
  } as never) as unknown as AnyRoute;
  const router = createRouter({
    routeTree: root.addChildren([chat.addChildren([detail])]),
    history: createMemoryHistory({ initialEntries: [`/automations/automation-1${search}`] }),
  });
  await render(
    <QueryClientProvider client={queryClient}>
      <RouterProvider router={router} />
    </QueryClientProvider>,
  );
  return queryClient;
}

const nameField = () => page.getByRole("textbox", { name: "Automation name" });

beforeEach(() => {
  vi.clearAllMocks();
  fixture.local.list.mockResolvedValue(list("Local automation"));
  fixture.remote.list.mockResolvedValue(list("Host automation"));
  fixture.remote.update.mockImplementation(async (input: object) => ({
    ...definition("Host automation"),
    ...input,
  }));
  fixture.remote.runNow.mockResolvedValue({ run: { threadId: null, status: "pending" } });
  hostStores.setStatus(hostId, "live");
  hostStores.get(hostId).setState({
    sidebarThreadSummaryById: {
      "thread-1": makeThread({ id: "thread-1" as never, title: "Host thread" }),
    } as never,
    threadIds: ["thread-1" as never],
  });
});

it("reads and changes the host's automation, and opens its thread on that host", async () => {
  const queryClient = await open();
  await expect.element(nameField()).toHaveValue("Host automation");

  await page.getByRole("button", { name: "Run now" }).click();
  await expect.poll(() => fixture.remote.runNow.mock.calls.length).toBe(1);
  await page.getByRole("button", { name: "Pause" }).click();
  await expect
    .poll(() => fixture.remote.update.mock.calls)
    .toEqual([[{ id: "automation-1", enabled: false }]]);
  await page.getByRole("button", { name: "Host thread" }).click();
  expect(fixture.navigate).toHaveBeenLastCalledWith({
    to: "/$threadId",
    params: { threadId: `${hostId}~thread-1` },
  });
  await page.getByRole("button", { name: "Delete" }).click();
  await expect.poll(() => fixture.remote.delete.mock.calls).toEqual([[{ id: "automation-1" }]]);

  for (const call of [fixture.local.list, fixture.local.update, fixture.local.runNow]) {
    expect(call).not.toHaveBeenCalled();
  }
  expect(fixture.local.delete).not.toHaveBeenCalled();
  expect(fixture.local.getMemory).not.toHaveBeenCalled();
  const automationKeys = queryClient
    .getQueryCache()
    .getAll()
    .map((query) => query.queryKey)
    .filter(([root]) => String(root).startsWith("automation"));
  expect(automationKeys.length).toBeGreaterThan(1);
  for (const key of automationKeys) expect(key).toContain(hostId);
});

it("follows the host's events", async () => {
  await open();
  await expect.element(nameField()).toHaveValue("Host automation");
  await expect.poll(() => fixture.remote.listeners.size).toBe(1);
  const event: AutomationStreamEvent = {
    type: "definition-upserted",
    definition: { ...definition("Renamed there"), updatedAt: "2026-12-22T13:00:00.000Z" },
  };
  for (const listener of fixture.remote.listeners) listener(event);
  await expect.element(nameField()).toHaveValue("Renamed there");
});

it("says an offline host is offline instead of showing this computer's automation", async () => {
  hostStores.setStatus(hostId, "stale");
  fixture.remote.list.mockRejectedValue(new Error("This host is not connected."));
  await open();
  await expect.element(page.getByText("This host is offline")).toBeVisible();
  expect(nameField().elements()).toHaveLength(0);
  expect(fixture.local.list).not.toHaveBeenCalled();
});

it("keeps a loaded automation readable but read-only once its host drops", async () => {
  await open();
  await expect.element(nameField()).toHaveValue("Host automation");
  hostStores.setStatus(hostId, "stale");
  await expect.element(page.getByText(/so this automation is read-only/u)).toBeVisible();
  await expect.element(nameField()).toBeDisabled();
  await expect.element(page.getByRole("button", { name: "Run now" })).toBeDisabled();
  await expect.element(page.getByRole("button", { name: "Delete" })).toBeDisabled();
});

it.each(["", `?host=${LOCAL_HOST_ID}`])(
  "shows this computer's automation for '%s'",
  async (search) => {
    await open(search);
    await expect.element(nameField()).toHaveValue("Local automation");
    expect(fixture.remote.list).not.toHaveBeenCalled();
  },
);
