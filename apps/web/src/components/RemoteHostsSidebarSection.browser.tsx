// FILE: RemoteHostsSidebarSection.browser.tsx
// Purpose: A remote host's project starts, shows and stops its dev server on that host.
// Layer: Sidebar UI test

import {
  ProjectId,
  SpaceId,
  type DesktopRemoteSshHostState,
  type DesktopRemoteSshState,
} from "@saint/contracts";
import { scopeProject, type HostId } from "@saint/shared/hostId";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, expect, it, vi } from "vitest";
import { page } from "vitest/browser";
import { render } from "vitest-browser-react";

import "../index.css";
import { hostStores } from "~/hosts/hostStores";
import { useProjectRunStore } from "~/projectRunStore";
import { useRemoteProjectSpacesStore } from "~/remoteProjectSpacesStore";
import { makeState, makeThread } from "~/storeTestFixtures";

const fixture = vi.hoisted(() => ({
  run: vi.fn(),
  stop: vi.fn(),
  dispatch: vi.fn(),
  hosts: new Set<string>(),
}));
vi.mock("@tanstack/react-router", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tanstack/react-router")>()),
  useNavigate: () => vi.fn(),
  useParams: () => null,
  useRouter: () => ({ state: { location: { search: {} } } }),
}));
vi.mock("~/hosts/hostApi", () => ({
  apiFor: (hostId: string) => {
    fixture.hosts.add(hostId);
    return {
      projects: {
        discoverScripts: async () => ({
          targets: [
            { cwd: "/srv/app", relativePath: "", scripts: [{ name: "dev", command: "bun dev" }] },
          ],
        }),
        runDevServer: fixture.run,
        stopDevServer: fixture.stop,
      },
      server: { listLocalServers: async () => ({ generatedAt: "", servers: [] }) },
      orchestration: { dispatchCommand: fixture.dispatch },
    };
  },
}));
vi.mock("./GitLabAuthControl", () => ({ GitLabAuthControl: () => null }));

import { RemoteHostProjects, type SidebarSpaces } from "./RemoteHostsSidebarSection";
import { SidebarProvider } from "./ui/sidebar";

const HOST = "ssh:0a1b2c3d" as HostId;
const PROJECT = ProjectId.makeUnsafe("project-remote-run");

afterEach(() => {
  hostStores.remove(HOST);
  useProjectRunStore.setState({ runsByProjectId: {} });
  useRemoteProjectSpacesStore.setState({ spaceByProjectId: {} });
});

const WORK = SpaceId.makeUnsafe("space-work");
const SPACES: SidebarSpaces = {
  activeSpaceId: null,
  all: [
    {
      id: WORK,
      name: "Work",
      icon: "bag",
      sortOrder: 0,
      createdAt: "2026-07-20T00:00:00.000Z",
      updatedAt: "2026-07-20T00:00:00.000Z",
    } as unknown as SidebarSpaces["all"][number],
  ],
  voidSpace: { name: "Void", icon: "dots" } as unknown as SidebarSpaces["voidSpace"],
};
const SSH = {
  hosts: [
    { host: "build-box", hostKey: "0a1b2c3d", phase: "connected", localPort: 4000, epoch: 1 },
  ] as unknown as DesktopRemoteSshHostState[],
  savedHosts: [],
} as unknown as DesktopRemoteSshState;

function connectHostWithProject() {
  const state = makeState(makeThread());
  hostStores.get(HOST).setState({
    ...state,
    threadsHydrated: true,
    projects: [
      { ...state.projects[0]!, id: PROJECT, name: "Remote app", cwd: "/srv/app", scripts: [] },
    ],
  });
  hostStores.setStatus(HOST, "live");
}

function sidebar(spaces: SidebarSpaces) {
  return (
    <QueryClientProvider client={new QueryClient()}>
      <SidebarProvider>
        <RemoteHostProjects state={SSH} spaces={spaces} />
      </SidebarProvider>
    </QueryClientProvider>
  );
}

it("files a host's project in one of this computer's Spaces", async () => {
  connectHostWithProject();
  const screen = await render(sidebar(SPACES));
  // Until it is filed, it lists in every Space.
  await page.getByText("Remote app").click({ button: "right" });
  await page.getByRole("menuitem", { name: "Move to space" }).click();
  await page.getByRole("menuitemradio", { name: "Work" }).click();
  expect(useRemoteProjectSpacesStore.getState().spaceByProjectId).toEqual({
    [scopeProject(HOST, PROJECT)]: WORK,
  });
  await expect.element(page.getByText("Remote app")).not.toBeInTheDocument();
  await screen.rerender(sidebar({ ...SPACES, activeSpaceId: WORK }));
  await expect.element(page.getByText("Remote app")).toBeVisible();
  // A deleted Space gives its projects back.
  await screen.rerender(sidebar({ ...SPACES, all: [] }));
  await expect.element(page.getByText("Remote app")).toBeVisible();
  await screen.unmount();
});

it("runs and stops a host project's dev server from its right-click menu", async () => {
  connectHostWithProject();
  fixture.dispatch.mockResolvedValue(undefined);
  fixture.stop.mockResolvedValue({ stopped: true });
  fixture.run.mockImplementation(async (input: { command: string; cwd: string }) => ({
    server: {
      projectId: PROJECT,
      command: input.command,
      cwd: input.cwd,
      pid: 7,
      startedAt: "2026-07-20T00:00:00.000Z",
      status: "running",
    },
  }));
  const screen = await render(sidebar(SPACES));

  const row = page.getByText("Remote app");
  await row.click({ button: "right" });
  await page.getByRole("menuitem", { name: "Start dev" }).click();
  await expect.element(page.getByLabelText("Command")).toHaveValue("bun dev");
  await page.getByRole("button", { name: "Run", exact: true }).click();
  await vi.waitFor(() =>
    expect(fixture.run).toHaveBeenCalledWith(
      expect.objectContaining({ projectId: PROJECT, command: "bun dev", cwd: "/srv/app" }),
    ),
  );
  expect(fixture.hosts).toContain(HOST);

  await expect.element(page.getByRole("dialog")).not.toBeInTheDocument();
  await row.click({ button: "right" });
  await page.getByRole("menuitem", { name: "Stop dev" }).click();
  await vi.waitFor(() => expect(fixture.stop).toHaveBeenCalledWith({ projectId: PROJECT }));
  await screen.unmount();
});
