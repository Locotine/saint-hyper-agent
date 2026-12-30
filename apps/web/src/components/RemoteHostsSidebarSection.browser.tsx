// FILE: RemoteHostsSidebarSection.browser.tsx
// Purpose: A remote host's project starts, shows and stops its dev server on that host.
// Layer: Sidebar UI test

import {
  ProjectId,
  type DesktopRemoteSshHostState,
  type DesktopRemoteSshState,
} from "@saint/contracts";
import type { HostId } from "@saint/shared/hostId";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, expect, it, vi } from "vitest";
import { page } from "vitest/browser";
import { render } from "vitest-browser-react";

import "../index.css";
import { hostStores } from "~/hosts/hostStores";
import { useProjectRunStore } from "~/projectRunStore";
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

import { RemoteHostProjects } from "./RemoteHostsSidebarSection";
import { SidebarProvider } from "./ui/sidebar";

const HOST = "ssh:0a1b2c3d" as HostId;
const PROJECT = ProjectId.makeUnsafe("project-remote-run");

afterEach(() => {
  hostStores.remove(HOST);
  useProjectRunStore.setState({ runsByProjectId: {} });
});

it("runs and stops a host project's dev server from its right-click menu", async () => {
  const state = makeState(makeThread());
  const base = state.projects[0]!;
  hostStores.get(HOST).setState({
    ...state,
    threadsHydrated: true,
    projects: [{ ...base, id: PROJECT, name: "Remote app", cwd: "/srv/app", scripts: [] }],
  });
  hostStores.setStatus(HOST, "live");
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
  const hostState = {
    host: "build-box",
    hostKey: "0a1b2c3d",
    phase: "connected",
    localPort: 4000,
    epoch: 1,
  } as unknown as DesktopRemoteSshHostState;
  const ssh = { hosts: [hostState], savedHosts: [] } as unknown as DesktopRemoteSshState;
  const screen = await render(
    <QueryClientProvider client={new QueryClient()}>
      <SidebarProvider>
        <RemoteHostProjects state={ssh} />
      </SidebarProvider>
    </QueryClientProvider>,
  );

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
