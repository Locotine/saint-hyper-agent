// FILE: ConversationStorageSettingsPanels.browser.tsx
// Purpose: Browser characterization for worktree association and archived-thread grouping.
// Layer: Browser UI test

import "../../index.css";

import { afterEach, describe, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

const harness = vi.hoisted(() => ({
  worktrees: [
    {
      workspaceRoot: "/repo",
      path: "/repo/.worktrees/feature",
    },
  ],
  threadShells: [] as Array<Record<string, unknown>>,
  remoteHostIds: [] as string[],
  remoteThreadShells: {} as Record<string, Array<Record<string, unknown>>>,
  remoteAliases: {} as Record<string, string>,
  projects: [{ id: "project-1", name: "Project One" }],
  removeDeletedThreadFromClientState: vi.fn(),
  mutateAsync: vi.fn(),
  invalidateQueries: vi.fn(),
  useQuery: vi.fn(),
  readThreadShells: vi.fn(),
  confirm: vi.fn(async (_message: string) => true),
  deleteArchivedThreadsFromClient: vi.fn(async (_input: { threadIds: string[] }) => {}),
  dispatchCommand: vi.fn(async (_hostId: string, _command: Record<string, unknown>) => ({
    sequence: 1,
  })),
}));

vi.mock("@tanstack/react-query", () => ({
  useQuery: () => {
    harness.useQuery();
    return { data: { worktrees: harness.worktrees }, isLoading: false, isError: false };
  },
  useMutation: () => ({ isPending: false, mutateAsync: harness.mutateAsync }),
  useQueryClient: () => ({ invalidateQueries: harness.invalidateQueries }),
}));

vi.mock("~/lib/serverReactQuery", () => ({
  serverQueryKeys: { worktrees: () => ["worktrees"] },
  serverWorktreesQueryOptions: () => ({ queryKey: ["worktrees"] }),
}));

vi.mock("~/lib/gitReactQuery", () => ({
  gitRemoveWorktreeMutationOptions: () => ({}),
}));

vi.mock("~/storeSelectors", () => ({
  createThreadShellsSelector: () => (state: { threadShells: unknown }) => {
    harness.readThreadShells();
    return state.threadShells;
  },
}));

function shellsFor(hostId: string) {
  return hostId === "local" ? harness.threadShells : (harness.remoteThreadShells[hostId] ?? []);
}

// `useStore` reads the store of the enclosing `HostScope`, like the real host-scoped hook.
vi.mock("~/store", async () => {
  const React = await import("react");
  const HostIdContext = React.createContext("local");
  return {
    HostIdContext,
    useStore: (selector: (store: Record<string, unknown>) => unknown) =>
      selector({
        projects: harness.projects,
        threadShells: shellsFor(React.useContext(HostIdContext)),
        removeDeletedThreadFromClientState: harness.removeDeletedThreadFromClientState,
      }),
  };
});

vi.mock("~/hosts/hostScope", async () => {
  const React = await import("react");
  const { HostIdContext } = (await import("~/store")) as unknown as {
    HostIdContext: React.Context<string>;
  };
  return {
    HostScope: ({ hostId, children }: { hostId: string; children: React.ReactNode }) =>
      React.createElement(HostIdContext.Provider, { value: hostId }, children),
    useHostId: () => React.useContext(HostIdContext),
  };
});

vi.mock("~/hosts/hostStores", () => ({
  useRemoteHostIds: () => harness.remoteHostIds,
  hostStores: {
    subscribe: () => () => {},
    hostIds: () => ["local", ...harness.remoteHostIds],
    peek: (hostId: string) => ({
      getState: () => {
        const shells = shellsFor(hostId);
        return {
          threadIds: shells.map((shell) => shell.id),
          threadShellById: Object.fromEntries(shells.map((shell) => [shell.id, shell])),
        };
      },
    }),
  },
}));

vi.mock("~/hosts/hostApi", () => ({
  apiFor: (hostId: string) => ({
    orchestration: {
      hostId,
      getShellSnapshot: async () => ({ threads: shellsFor(hostId) }),
      dispatchCommand: (command: Record<string, unknown>) =>
        harness.dispatchCommand(hostId, command),
    },
    automation: {
      list: async () => ({ definitions: [] }),
    },
  }),
}));

vi.mock("~/hooks/useRemoteSshState", () => ({ useRemoteSshState: () => null }));

vi.mock("./remoteHostsSettingsModel", () => ({
  remoteHostAlias: (_state: unknown, hostId: string) => harness.remoteAliases[hostId] ?? null,
}));

vi.mock("~/nativeApi", () => {
  const api = {
    dialogs: { confirm: harness.confirm },
    orchestration: {
      getShellSnapshot: async () => ({ threads: shellsFor("local") }),
      dispatchCommand: (command: Record<string, unknown>) =>
        harness.dispatchCommand("local", command),
    },
    automation: {
      list: async () => ({ definitions: [] }),
    },
  };
  return { readLocalNativeApi: () => api, ensureLocalNativeApi: () => api };
});

vi.mock("~/lib/archivedThreadDelete", () => ({
  deleteArchivedThreadsFromClient: harness.deleteArchivedThreadsFromClient,
}));

import { ArchivedSettingsPanel, WorktreesSettingsPanel } from "./ConversationStorageSettingsPanels";

function thread(overrides: Record<string, unknown>) {
  return {
    id: "thread",
    title: "Thread",
    projectId: "project-1",
    createdAt: "2026-01-01T00:00:00.000Z",
    updatedAt: "2026-01-01T00:00:00.000Z",
    archivedAt: null,
    worktreePath: null,
    associatedWorktreePath: null,
    ...overrides,
  };
}

describe("ConversationStorageSettingsPanels", () => {
  afterEach(() => {
    document.body.innerHTML = "";
    harness.threadShells = [];
    harness.remoteHostIds = [];
    harness.remoteThreadShells = {};
    harness.remoteAliases = {};
    harness.confirm.mockClear();
    harness.deleteArchivedThreadsFromClient.mockClear();
    harness.dispatchCommand.mockClear();
    harness.useQuery.mockClear();
    harness.readThreadShells.mockClear();
  });

  it("reads nothing while hidden and shows current data once opened", async () => {
    const panels = (active: boolean) => (
      <>
        <WorktreesSettingsPanel active={active} />
        <ArchivedSettingsPanel active={active} />
      </>
    );
    const screen = await render(panels(false));
    expect(harness.useQuery).not.toHaveBeenCalled();
    expect(harness.readThreadShells).not.toHaveBeenCalled();

    harness.threadShells = [
      thread({
        id: "linked",
        title: "Archived while hidden",
        worktreePath: "/repo/.worktrees/feature",
        archivedAt: "2026-01-02T00:00:00.000Z",
      }),
    ];
    await screen.rerender(panels(true));

    await expect.element(screen.getByText("Archived while hidden").first()).toBeVisible();
    expect(screen.getByText("Archived while hidden").elements()).toHaveLength(2);
  });

  it("uses one association rule for direct and associated worktree paths", async () => {
    harness.threadShells = [
      thread({
        id: "direct",
        title: "Direct link",
        worktreePath: "/repo/.worktrees/feature",
      }),
      thread({
        id: "associated",
        title: "Associated link",
        associatedWorktreePath: "/repo/.worktrees/feature",
      }),
      thread({ id: "other", title: "Other worktree", worktreePath: "/repo/.worktrees/other" }),
    ];

    await render(<WorktreesSettingsPanel active />);

    expect(document.body.textContent).toContain("Direct link");
    expect(document.body.textContent).toContain("Associated link");
    expect(document.body.textContent).not.toContain("Other worktree");
  });

  it("sorts archived threads once and keeps orphaned projects visible", async () => {
    harness.threadShells = [
      thread({
        id: "older",
        title: "Older archived",
        archivedAt: "2026-01-02T00:00:00.000Z",
      }),
      thread({
        id: "newer",
        title: "Newer archived",
        archivedAt: "2026-01-03T00:00:00.000Z",
      }),
      thread({
        id: "orphan",
        title: "Orphan archived",
        projectId: "missing-project",
        archivedAt: "2026-01-04T00:00:00.000Z",
      }),
    ];

    await render(<ArchivedSettingsPanel active />);

    const text = document.body.textContent ?? "";
    expect(text.indexOf("Newer archived")).toBeLessThan(text.indexOf("Older archived"));
    expect(text).toContain("Unknown project");
    expect(text).toContain("Orphan archived");
  });

  it("lists each archived subtree once and exposes a child archived without its parent", async () => {
    harness.threadShells = [
      thread({ id: "active-parent", title: "Active parent" }),
      thread({
        id: "recoverable-child",
        title: "Recoverable archived child",
        parentThreadId: "active-parent",
        archivedAt: "2026-01-02T00:00:00.000Z",
      }),
      thread({
        id: "archived-parent",
        title: "Archived parent",
        archivedAt: "2026-01-03T00:00:00.000Z",
      }),
      thread({
        id: "represented-child",
        title: "Represented archived child",
        parentThreadId: "archived-parent",
        archivedAt: "2026-01-03T00:00:00.000Z",
      }),
    ];

    await render(<ArchivedSettingsPanel active />);

    const text = document.body.textContent ?? "";
    expect(text).toContain("Recoverable archived child");
    expect(text).toContain("Archived parent");
    expect(text).not.toContain("Represented archived child");
  });

  it("deletes every archived subtree, children before parents, after one confirmation", async () => {
    harness.threadShells = [
      thread({ id: "active", title: "Active thread" }),
      thread({ id: "first", title: "First archived", archivedAt: "2026-01-02T00:00:00.000Z" }),
      thread({
        id: "first-child",
        title: "First child",
        parentThreadId: "first",
        archivedAt: "2026-01-02T00:00:00.000Z",
      }),
      thread({
        id: "second",
        title: "Second archived",
        projectId: "missing-project",
        archivedAt: "2026-01-03T00:00:00.000Z",
      }),
    ];

    const screen = await render(<ArchivedSettingsPanel active />);
    await expect.element(screen.getByText("This computer · 2 archived threads")).toBeVisible();
    expect(document.body.textContent).toContain("Local");
    expect(document.body.textContent).toContain("Project One");
    await screen.getByRole("button", { name: "Delete all" }).click();

    await vi.waitFor(() => expect(harness.deleteArchivedThreadsFromClient).toHaveBeenCalledOnce());
    expect(harness.confirm).toHaveBeenCalledOnce();
    expect(harness.confirm.mock.calls[0]?.[0]).toContain("all 2 archived threads");
    expect(harness.deleteArchivedThreadsFromClient.mock.calls[0]?.[0]).toMatchObject({
      threadIds: ["first-child", "first", "second"],
    });
  });

  it("does not delete anything when delete all is cancelled", async () => {
    harness.threadShells = [
      thread({ id: "only", title: "Only archived", archivedAt: "2026-01-02T00:00:00.000Z" }),
    ];
    harness.confirm.mockResolvedValueOnce(false);

    const screen = await render(<ArchivedSettingsPanel active />);
    await screen.getByRole("button", { name: "Delete all" }).click();

    await vi.waitFor(() => expect(harness.confirm).toHaveBeenCalledOnce());
    expect(harness.deleteArchivedThreadsFromClient).not.toHaveBeenCalled();
  });
  it("lists a connected host's archived threads and deletes them on that host", async () => {
    harness.remoteHostIds = ["ssh:ac-ubuntu-7"];
    harness.remoteAliases = { "ssh:ac-ubuntu-7": "ac-ubuntu-7" };
    harness.remoteThreadShells = {
      "ssh:ac-ubuntu-7": [
        thread({ id: "remote-active", title: "Remote active" }),
        thread({
          id: "remote-archived",
          title: "Remote archived",
          archivedAt: "2026-01-02T00:00:00.000Z",
        }),
      ],
    };

    const screen = await render(<ArchivedSettingsPanel active />);
    await expect.element(screen.getByText("ac-ubuntu-7 · 1 archived thread")).toBeVisible();
    expect(document.body.textContent).toContain("Remote · ac-ubuntu-7");
    expect(document.body.textContent).toContain("Project One");
    expect(document.body.textContent).toContain("Remote archived");
    expect(document.body.textContent).not.toContain("Remote active");
    expect(document.body.textContent).not.toContain("No archived threads");

    await screen.getByRole("button", { name: "Delete all" }).click();
    await vi.waitFor(() => expect(harness.deleteArchivedThreadsFromClient).toHaveBeenCalledOnce());
    expect(harness.deleteArchivedThreadsFromClient.mock.calls[0]?.[0]).toMatchObject({
      api: { hostId: "ssh:ac-ubuntu-7" },
      threadIds: ["remote-archived"],
    });
  });

  it("cleans up inactive threads older than 7 days across local and remote hosts from Archived", async () => {
    const oldDate = new Date(Date.now() - 10 * 24 * 60 * 60 * 1000).toISOString();
    const recentDate = new Date(Date.now() - 2 * 24 * 60 * 60 * 1000).toISOString();
    harness.threadShells = [
      thread({ id: "local-stale", title: "Local stale", createdAt: oldDate, updatedAt: oldDate }),
      thread({
        id: "local-pinned-stale",
        title: "Local pinned",
        createdAt: oldDate,
        updatedAt: oldDate,
        isPinned: true,
      }),
      thread({
        id: "local-recent",
        title: "Local recent",
        createdAt: recentDate,
        updatedAt: recentDate,
      }),
    ];
    harness.remoteHostIds = ["ssh:ac-ubuntu-7"];
    harness.remoteAliases = { "ssh:ac-ubuntu-7": "ac-ubuntu-7" };
    harness.remoteThreadShells = {
      "ssh:ac-ubuntu-7": [
        thread({
          id: "remote-stale",
          title: "Remote stale",
          createdAt: oldDate,
          updatedAt: oldDate,
        }),
      ],
    };

    const screen = await render(<ArchivedSettingsPanel active />);
    await expect
      .element(
        screen.getByText("2 threads older than 7 days ready to archive (1 Local · 1 Remote)."),
      )
      .toBeVisible();

    await screen.getByRole("button", { name: "Clean up now" }).click();

    await vi.waitFor(() => expect(harness.dispatchCommand).toHaveBeenCalledTimes(2));
    expect(harness.confirm).toHaveBeenCalledOnce();
    expect(harness.dispatchCommand).toHaveBeenCalledWith(
      "local",
      expect.objectContaining({ type: "thread.archive", threadId: "local-stale" }),
    );
    expect(harness.dispatchCommand).toHaveBeenCalledWith(
      "ssh:ac-ubuntu-7",
      expect.objectContaining({ type: "thread.archive", threadId: "remote-stale" }),
    );
  });
});
