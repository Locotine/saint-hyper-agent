// FILE: NewAutomationHost.browser.tsx
// Purpose: The Automations panel lists connected hosts' automations, and a new one is created on
//          the computer that owns the chosen project.
// Layer: Vitest browser tests

import "../../index.css";

import { ProjectId, type AutomationDefinition } from "@saint/contracts";
import { LOCAL_HOST_ID, sshHostId } from "@saint/shared/hostId";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { useState } from "react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { page } from "vitest/browser";
import { render } from "vitest-browser-react";

const fixture = vi.hoisted(() => {
  const server = () => ({ list: vi.fn(), create: vi.fn() });
  const local = server();
  const remote = server();
  const api = (automation: ReturnType<typeof server>) => ({
    automation: { ...automation, onEvent: () => () => undefined },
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
  useParams: () => null,
  useSearch: () => "local",
}));
vi.mock("~/nativeApi", async (importOriginal) => ({
  ...(await importOriginal<typeof import("~/nativeApi")>()),
  readLocalNativeApi: () => fixture.localApi,
  ensureLocalNativeApi: () => fixture.localApi,
}));
vi.mock("~/hosts/hostApi", () => ({
  apiFor: (hostId: string) => (hostId === "local" ? fixture.localApi : fixture.remoteApi),
}));

import { hostStores } from "~/hosts/hostStores";
import { useRailShellStore } from "~/railShellStore";
import { Route as AutomationsRoute } from "~/routes/_chat.automations.index";
import { makeState, makeThread } from "~/storeTestFixtures";
import { RailAutomationsPanel } from "../RailAutomationsPanel";
import { SidebarProvider } from "../ui/sidebar";

const HOST = sshHostId("a1b2c3d4");

const definition = (id: string, name: string, projectId: string) =>
  ({
    id,
    name,
    prompt: "Check it",
    projectId,
    sourceThreadId: null,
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
  }) as unknown as AutomationDefinition;

function Panel() {
  const [open, setOpen] = useState(false);
  return <RailAutomationsPanel createOpen={open} onCreateOpenChange={setOpen} />;
}

beforeEach(() => {
  const state = makeState(makeThread());
  const base = state.projects[0]!;
  hostStores.get(LOCAL_HOST_ID).setState({
    ...state,
    projects: [{ ...base, id: ProjectId.makeUnsafe("project-here"), name: "Here app" }],
  });
  hostStores.get(HOST).setState({
    ...state,
    projects: [{ ...base, id: ProjectId.makeUnsafe("project-there"), name: "There app" }],
  });
  hostStores.setStatus(HOST, "live");
  const list = (item: AutomationDefinition) => ({ definitions: [item], runs: [], memories: [] });
  fixture.local.list.mockResolvedValue(list(definition("a-here", "Local digest", "project-here")));
  fixture.remote.list.mockResolvedValue(
    list(definition("a-there", "Host digest", "project-there")),
  );
});
afterEach(() => {
  hostStores.remove(HOST);
  vi.clearAllMocks();
});

const mount = () =>
  render(
    <QueryClientProvider
      client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}
    >
      <SidebarProvider>
        <Panel />
      </SidebarProvider>
    </QueryClientProvider>,
  );

it("lists a host's automations under its name and opens them on the host", async () => {
  const screen = await mount();
  await expect.element(page.getByText("Local digest")).toBeVisible();
  await page.getByText("Host digest").click();
  expect(fixture.navigate).toHaveBeenCalledWith(
    expect.objectContaining({ params: { automationId: "a-there" }, search: { host: HOST } }),
  );
  await page.getByText("Local digest").click();
  expect(fixture.navigate.mock.lastCall![0]).not.toHaveProperty("search");
  await screen.unmount();
});

it("creates the automation on the computer that owns the chosen project", async () => {
  fixture.remote.create.mockImplementation(async () =>
    definition("a-new", "Nightly check", "project-there"),
  );
  const screen = await mount();
  await page.getByRole("button", { name: "New automation" }).click();
  await page.getByLabelText("Automation title").fill("Nightly check");
  await page.getByLabelText("Automation prompt").fill("Look for crashes");
  await page.getByRole("button", { name: "Here app" }).click();
  await page.getByRole("menuitemradio", { name: "There app" }).click();
  // The draft survives the change of computer.
  await expect.element(page.getByLabelText("Automation title")).toHaveValue("Nightly check");
  for (const risk of page.getByRole("dialog").getByRole("checkbox").all()) await risk.click();
  await page.getByRole("button", { name: "Create", exact: true }).click();
  await vi.waitFor(() =>
    expect(fixture.remote.create).toHaveBeenCalledWith(
      expect.objectContaining({ name: "Nightly check", projectId: "project-there" }),
    ),
  );
  expect(fixture.remote.create.mock.calls[0]![0]).not.toHaveProperty("providerOptions");
  expect(fixture.local.create).not.toHaveBeenCalled();
  await screen.unmount();
});

it("starts on the host when only it has a project, and renders before any project is known", async () => {
  const there = hostStores.get(HOST).getState().projects;
  hostStores.get(LOCAL_HOST_ID).setState({ projects: [] });
  hostStores.get(HOST).setState({ projects: [] });
  const screen = await mount();
  const create = page.getByRole("button", { name: "New automation" });
  await expect.element(create).toBeDisabled();
  hostStores.get(HOST).setState({ projects: there });
  await create.click();
  await expect.element(page.getByRole("button", { name: "There app" })).toBeVisible();
  await screen.unmount();
});

const mountPhonePage = async () => {
  await page.viewport(390, 844);
  const AutomationsPage = AutomationsRoute.options.component!;
  return render(
    <QueryClientProvider
      client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}
    >
      <SidebarProvider>
        <AutomationsPage />
      </SidebarProvider>
    </QueryClientProvider>,
  );
};

it("lists every computer's automations on the page itself on a phone", async () => {
  const screen = await mountPhonePage();
  await expect.element(page.getByText("Local digest")).toBeVisible();
  await expect.element(page.getByText("Host digest")).toBeVisible();
  await screen.unmount();
});

it("shows on a phone the dialog that search or the drawer asked for", async () => {
  const screen = await mountPhonePage();
  useRailShellStore.getState().setAutomationCreateOpen(true);
  await expect.element(page.getByLabelText("Automation title")).toBeVisible();
  await page.getByRole("button", { name: "Cancel" }).click();
  expect(useRailShellStore.getState().automationCreateOpen).toBe(false);
  await screen.unmount();
});
