// FILE: RemoteHubsSection.browser.tsx
// Purpose: A connected host's hubs list with their chats, and are made and unarchived on that host.
// Layer: Sidebar UI test

import {
  ProjectId,
  ThreadId,
  type DesktopRemoteSshState,
  type ProjectAgentSummary,
} from "@saint/contracts";
import { scopeThread, type HostId } from "@saint/shared/hostId";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { page } from "vitest/browser";
import { render } from "vitest-browser-react";

import "../index.css";
import { hostStores } from "~/hosts/hostStores";
import { makeReadModelThread, makeShellSnapshot, makeState, makeThread } from "~/storeTestFixtures";
import type { SidebarThreadSummary } from "~/types";

const fixture = vi.hoisted(() => ({
  hosts: new Set<string>(),
  dispatch: vi.fn(),
  snapshot: vi.fn(),
  listSummaries: vi.fn(),
  unarchive: vi.fn(),
  openThread: vi.fn(),
  settings: vi.fn(),
}));
vi.mock("@tanstack/react-router", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tanstack/react-router")>()),
  useNavigate: () => vi.fn(),
  useParams: () => null,
  useRouter: () => ({ state: { location: { search: {} } } }),
}));
vi.mock("~/hosts/hostApi", () => {
  const api = {
    projects: { discoverScripts: async () => ({ targets: [] }) },
    server: {
      listLocalServers: async () => ({ generatedAt: "", servers: [] }),
      getConfig: async () => ({ groupsWorkspaceRoot: "/srv/hubs", providers: [] }),
    },
    orchestration: {
      dispatchCommand: fixture.dispatch,
      getShellSnapshot: fixture.snapshot,
    },
    projectAgent: {
      listSummaries: fixture.listSummaries,
      unarchiveGroup: fixture.unarchive,
      onEvent: () => () => undefined,
    },
  };
  return {
    apiFor: (hostId: string) => {
      fixture.hosts.add(hostId);
      return api;
    },
  };
});
vi.mock("./remoteThreadNavigation", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./remoteThreadNavigation")>()),
  useOpenHostThread: () => fixture.openThread,
}));
vi.mock("./chat/group/GroupSettingsDialog", () => ({
  GroupSettingsDialog: (props: { projectId: string; mode: string }) => {
    fixture.settings(props.projectId, props.mode);
    return null;
  },
}));

import { projectAgentSummariesFor } from "./chat/project/useProjectAgentSummaries";
import { RemoteHubsSection } from "./RemoteHubsSection";
import { SidebarProvider } from "./ui/sidebar";

const HOST = "ssh:0a1b2c3d" as HostId;
const HUB = ProjectId.makeUnsafe("hub-remote");
const OLD_HUB = ProjectId.makeUnsafe("hub-old");
const COORDINATOR = ThreadId.makeUnsafe("coordinator-remote");
const SSH = {
  hosts: [
    { host: "build-box", hostKey: "0a1b2c3d", phase: "connected", localPort: 4000, epoch: 1 },
  ],
  savedHosts: [],
} as unknown as DesktopRemoteSshState;

const summary = (overrides: Partial<ProjectAgentSummary>): ProjectAgentSummary => ({
  projectId: HUB,
  configured: true,
  coordinatorName: "Remote lead",
  coordinatorThreadId: COORDINATOR,
  coordinatorIcon: null,
  coordinatorColor: null,
  coordinatorStatus: "idle",
  revision: 1,
  memberThreadIds: [],
  needsYouThreadIds: [],
  ...overrides,
});

beforeEach(() => {
  const state = makeState(makeThread());
  const base = state.projects[0]!;
  const thread = makeThread() as unknown as SidebarThreadSummary;
  const chat = ThreadId.makeUnsafe("hub-chat");
  hostStores.get(HOST).setState({
    ...state,
    threadsHydrated: true,
    projects: [
      { ...base, id: HUB, name: "Remote hub", kind: "group", cwd: "/srv/hubs/remote-hub" },
      { ...base, id: OLD_HUB, name: "Old hub", kind: "group", cwd: "/srv/hubs/old-hub" },
    ],
    sidebarThreadSummaryById: {
      [COORDINATOR]: { ...thread, id: COORDINATOR, projectId: HUB, title: "Coordinator chat" },
      [chat]: { ...thread, id: chat, projectId: HUB, title: "Plan the rollout" },
    },
  });
  hostStores.setStatus(HOST, "live");
  fixture.listSummaries.mockResolvedValue({
    summaries: [
      summary({}),
      summary({
        projectId: OLD_HUB,
        coordinatorName: "Old lead",
        coordinatorThreadId: ThreadId.makeUnsafe("coordinator-old"),
        archivedAt: "2026-07-20T00:00:00.000Z",
      }),
    ],
  });
});

afterEach(() => {
  hostStores.remove(HOST);
  projectAgentSummariesFor(HOST).store.setState({
    summariesByProjectId: new Map(),
    loaded: false,
  });
  vi.clearAllMocks();
});

const mount = () =>
  render(
    <QueryClientProvider client={new QueryClient()}>
      <SidebarProvider>
        <RemoteHubsSection
          state={SSH}
          activeThreadParam={null}
          renderListSectionHeader={(label, toolbar) => (
            <div>
              <h2>{label}</h2>
              {toolbar}
            </div>
          )}
        />
      </SidebarProvider>
    </QueryClientProvider>,
  );

it("lists a host's hub with its chats and opens its coordinator on the host", async () => {
  const screen = await mount();
  await expect.element(page.getByRole("heading", { name: "build-box" })).toBeVisible();
  await expect.element(page.getByText("Plan the rollout")).toBeVisible();
  // The coordinator is the hub's own row, not one of its chats.
  expect(page.getByText("Coordinator chat").elements()).toHaveLength(1);
  await page.getByRole("button", { name: "Open Coordinator chat" }).click();
  expect(fixture.openThread).toHaveBeenCalledWith(scopeThread(HOST, COORDINATOR));
  await screen.unmount();
});

it("unarchives a hub on the host that has it", async () => {
  fixture.unarchive.mockRejectedValue(new Error("stop here"));
  const screen = await mount();
  await page.getByRole("button", { name: "Archived hubs" }).click();
  await page.getByRole("button", { name: "Archived hub Old hub" }).hover();
  await page.getByRole("button", { name: "Unarchive Old hub" }).click();
  await vi.waitFor(() =>
    expect(fixture.unarchive).toHaveBeenCalledWith(expect.objectContaining({ projectId: OLD_HUB })),
  );
  expect([...fixture.hosts]).toEqual([HOST]);
  await screen.unmount();
});

it("makes a new hub in the host's hubs folder and offers its coordinator setup", async () => {
  fixture.dispatch.mockResolvedValue({ sequence: 2 });
  fixture.snapshot.mockImplementation(async () => {
    const { projectId, title, workspaceRoot } = fixture.dispatch.mock.calls[0]![0];
    const [project] = makeShellSnapshot(makeReadModelThread({})).projects;
    return {
      ...makeShellSnapshot(makeReadModelThread({})),
      projects: [{ ...project!, id: projectId, title, workspaceRoot, kind: "group" }],
      threads: [],
    };
  });
  const screen = await mount();
  const newHub = page.getByRole("button", { name: "New hub on build-box" });
  await expect.element(newHub).toBeEnabled();
  await newHub.click();
  await page.getByPlaceholder("Hub name").fill("Release train");
  await page.getByRole("button", { name: "Create hub" }).click();
  await vi.waitFor(() => expect(fixture.dispatch).toHaveBeenCalled());
  const command = fixture.dispatch.mock.calls[0]![0];
  expect(command).toMatchObject({
    type: "project.create",
    kind: "group",
    title: "Release train",
    workspaceRoot: "/srv/hubs/release-train",
  });
  await vi.waitFor(() =>
    expect(fixture.settings).toHaveBeenCalledWith(command.projectId, "onboarding"),
  );
  await screen.unmount();
});
