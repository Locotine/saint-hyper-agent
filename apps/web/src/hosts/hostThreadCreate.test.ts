import {
  ProjectId,
  ThreadId,
  type ServerConfig,
  type ServerProviderStatus,
} from "@saint/contracts";
import { scopeProject, sshHostId } from "@saint/shared/hostId";
import { QueryClient } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";

const dispatchCommand = vi.fn(async (_command: Record<string, unknown>) => undefined);
let hostProviders: unknown[] = [];
let refreshedHostProviders: unknown[] | null = null;
const refreshProviders = vi.fn(async () => ({
  providers: refreshedHostProviders ?? hostProviders,
}));
const getConfig = vi.fn(async () => ({ providers: hostProviders }));
let hostThread: Record<string, unknown> | null = null;
/** A chat in another project of the host. */
let otherHostThread: Record<string, unknown> | null = null;
vi.mock("../threadDerivation", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../threadDerivation")>()),
  getThreadFromState: (_state: unknown, id: string) =>
    id === "thread-other" ? otherHostThread : hostThread,
}));
let storedSettings: Record<string, unknown> = {
  defaultProvider: "claudeAgent" as const as string,
  defaultModel: "claude-opus-5-5",
  defaultEffort: "medium",
  providerOrder: [] as string[],
  hiddenProviders: [] as string[],
  defaultThreadEnvMode: "local",
};
vi.mock("./hostScope", () => ({
  hostHandle: () => ({
    requireApi: () => ({
      orchestration: {
        dispatchCommand,
        getShellSnapshot: async () => ({
          projects: [
            {
              id: "project-2",
              title: "remote-repo",
              workspaceRoot: "/srv/remote-repo",
              defaultModelSelection: { provider: "claudeAgent", model: "claude-opus-5-5" },
            },
          ],
          threads: [],
        }),
      },
      server: {
        getConfig,

        refreshProviders,
      },
    }),
    store: {
      getState: () => ({
        projects: [
          {
            id: "project-1",
            kind: "project",
            defaultModelSelection: { provider: "codex", model: "gpt-5" },
          },
        ],
        threadIds: [
          ...(hostThread ? ["thread-1"] : []),
          ...(otherHostThread ? ["thread-other"] : []),
        ],
      }),
    },
  }),
}));
vi.mock("../appSettings", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../appSettings")>()),
  readStoredAppSettings: () => storedSettings,
}));

import { useProjectEnvironmentStore } from "../projectEnvironmentStore";
import { refreshRemoteHostProviderStatuses } from "../lib/serverReactQuery";
import {
  addHostProjectAtPath,
  createHostThread,
  defaultHostEnvMode,
  renameHostProject,
  setHostProjectPinned,
  updateHostThreadMeta,
} from "./hostThreadCreate";

const status = (provider: string, available: boolean, overrides: Record<string, unknown> = {}) => ({
  provider,
  instanceId: provider,
  driver: provider,
  available,
  enabled: true,
  status: available ? "ready" : "error",
  authStatus: available ? "authenticated" : "unknown",
  checkedAt: "2026-11-05T00:00:00.000Z",
  ...overrides,
});

const hostId = sshHostId("a1b2c3d4");
const projectId = ProjectId.makeUnsafe("project-1");

beforeEach(() => {
  dispatchCommand.mockClear();
  useProjectEnvironmentStore.setState({ envModeByProjectId: {} });
  refreshProviders.mockClear();
  getConfig.mockClear();
  hostThread = null;
  otherHostThread = null;

  hostProviders = [];
  refreshedHostProviders = null;
  storedSettings = {
    defaultProvider: "claudeAgent",
    defaultModel: "claude-opus-5-5",
    defaultEffort: "medium",
    providerOrder: [],
    hiddenProviders: [],
  };
});

describe("defaultHostEnvMode", () => {
  it("follows Settings, then the mode last used in the project; terminals stay local", () => {
    storedSettings = { ...storedSettings, defaultThreadEnvMode: "local" };
    expect(defaultHostEnvMode(hostId, projectId)).toBe("local");
    storedSettings = { ...storedSettings, defaultThreadEnvMode: "worktree" };
    expect(defaultHostEnvMode(hostId, projectId)).toBe("worktree");
    expect(defaultHostEnvMode(hostId, projectId, "terminal")).toBe("local");
    const scoped = scopeProject(hostId, projectId);
    useProjectEnvironmentStore.getState().setProjectEnvMode(scoped, "local");
    expect(defaultHostEnvMode(hostId, projectId)).toBe("local");
  });
});

describe("host project commands", () => {
  it("renames a project on the host through project.meta.update", async () => {
    await renameHostProject(hostId, projectId, "Renamed");
    expect(dispatchCommand).toHaveBeenLastCalledWith(
      expect.objectContaining({ type: "project.meta.update", projectId, title: "Renamed" }),
    );
  });

  it("pins and unpins a project on the host", async () => {
    await setHostProjectPinned(hostId, projectId, true);
    expect(dispatchCommand).toHaveBeenLastCalledWith(
      expect.objectContaining({ type: "project.meta.update", projectId, isPinned: true }),
    );
    await setHostProjectPinned(hostId, projectId, false);
    expect(dispatchCommand).toHaveBeenLastCalledWith(expect.objectContaining({ isPinned: false }));
  });
});

describe("host thread commands", () => {
  it("renames and pins a thread on the host through thread.meta.update", async () => {
    const threadId = ThreadId.makeUnsafe("thread-1");
    await updateHostThreadMeta(hostId, threadId, { title: "Renamed" });
    expect(dispatchCommand).toHaveBeenLastCalledWith(
      expect.objectContaining({ type: "thread.meta.update", threadId, title: "Renamed" }),
    );
    await updateHostThreadMeta(hostId, threadId, { isPinned: true });
    expect(dispatchCommand).toHaveBeenLastCalledWith(expect.objectContaining({ isPinned: true }));
  });
});

describe("createHostThread", () => {
  it("keeps worktree mode when the worktree is still to be made", async () => {
    hostProviders = [status("claudeAgent", true)];
    await createHostThread(hostId, projectId, { envMode: "worktree" });
    expect(dispatchCommand).toHaveBeenLastCalledWith(
      expect.objectContaining({ envMode: "worktree", worktreePath: null }),
    );
  });

  it("joins the same request while the host is still creating the thread", async () => {
    hostProviders = [status("claudeAgent", true)];
    const [first, again, terminal] = await Promise.all([
      createHostThread(hostId, projectId),
      createHostThread(hostId, projectId),
      createHostThread(hostId, projectId, { entryPoint: "terminal" }),
    ]);
    expect(again).toBe(first);
    expect(terminal).not.toBe(first);
    expect(dispatchCommand).toHaveBeenCalledTimes(2);

    // Once it exists, the next click asks for another one.
    expect(await createHostThread(hostId, projectId)).not.toBe(first);
    expect(dispatchCommand).toHaveBeenCalledTimes(3);
  });

  it("tries again after a request that failed", async () => {
    hostProviders = [status("claudeAgent", true)];
    dispatchCommand.mockRejectedValueOnce(new Error("host is busy"));
    await expect(createHostThread(hostId, projectId)).rejects.toThrow("host is busy");
    await expect(createHostThread(hostId, projectId)).resolves.toBeTruthy();
  });
  it("asks the host nothing when its last chat already ran the default provider", async () => {
    hostThread = {
      projectId,
      updatedAt: "2026-12-30T00:00:00.000Z",
      modelSelection: { provider: "claudeAgent", model: "claude-opus-5-5" },
      latestTurn: { state: "completed" },
    };
    await createHostThread(hostId, projectId);
    expect(getConfig).not.toHaveBeenCalled();
    expect(dispatchCommand).toHaveBeenLastCalledWith(
      expect.objectContaining({
        modelSelection: expect.objectContaining({ provider: "claudeAgent" }),
      }),
    );

    // A chat that never got an answer proves nothing about what the host has.
    hostThread = { ...hostThread, latestTurn: { state: "error" } };
    hostProviders = [status("claudeAgent", true)];
    await createHostThread(hostId, projectId);
    expect(getConfig).toHaveBeenCalledTimes(1);
  });

  it("asks the host nothing when another project's chat already ran the default provider", async () => {
    otherHostThread = {
      projectId: "project-2",
      updatedAt: "2026-12-30T00:00:00.000Z",
      modelSelection: { provider: "claudeAgent", model: "claude-opus-5-5" },
      latestTurn: { state: "completed" },
    };
    await createHostThread(hostId, projectId);
    expect(getConfig).not.toHaveBeenCalled();
    expect(refreshProviders).not.toHaveBeenCalled();
  });

  it("starts with Settings' default provider when the host has it", async () => {
    hostProviders = [status("codex", true), status("claudeAgent", true)];
    await createHostThread(hostId, projectId);
    expect(dispatchCommand).toHaveBeenLastCalledWith(
      expect.objectContaining({
        modelSelection: expect.objectContaining({ provider: "claudeAgent" }),
      }),
    );
  });

  it("falls back to the provider the host has when it lacks the default one", async () => {
    hostProviders = [status("codex", true), status("claudeAgent", false)];
    await createHostThread(hostId, projectId);
    expect(dispatchCommand).toHaveBeenLastCalledWith(
      expect.objectContaining({ modelSelection: expect.objectContaining({ provider: "codex" }) }),
    );
  });

  it("refreshes a cold remote host (disabled-only config) and picks Claude over a 1.1.12 codex default", async () => {
    storedSettings = {
      defaultProvider: "codex",
      defaultModel: "claude-opus-5-5",
      defaultEffort: "medium",
      providerOrder: ["codex", "claudeAgent"],
      hiddenProviders: ["claudeAgent"],
    };
    // A newly booted remote server can list only disabled providers until
    // providerHealth.refresh runs.
    hostProviders = [
      status("antigravity", false, { enabled: false }),
      status("antigravity", false, { enabled: false }),
    ];
    refreshedHostProviders = [
      status("codex", false),
      status("claudeAgent", true),
      status("antigravity", false, { enabled: false }),
    ];

    await createHostThread(hostId, projectId);

    expect(refreshProviders).toHaveBeenCalledTimes(1);
    expect(dispatchCommand).toHaveBeenLastCalledWith(
      expect.objectContaining({
        type: "thread.create",
        modelSelection: expect.objectContaining({ provider: "claudeAgent" }),
      }),
    );
    const createdCommand = dispatchCommand.mock.lastCall?.[0] as
      | { modelSelection?: { model?: string } }
      | undefined;
    expect(createdCommand?.modelSelection?.model).toBeTruthy();
    expect(createdCommand?.modelSelection?.model).not.toMatch(/^gpt-/i);
  });

  it("seeds a new remote project with Claude when getConfig has no probed enabled providers yet", async () => {
    storedSettings = {
      defaultProvider: "codex",
      defaultModel: "gpt-5.4",
      defaultEffort: "medium",
      providerOrder: [],
      hiddenProviders: [],
    };
    hostProviders = [];
    refreshedHostProviders = [status("codex", false), status("claudeAgent", true)];

    await addHostProjectAtPath(hostId, "/srv/remote-repo");

    expect(refreshProviders).toHaveBeenCalledTimes(1);
    expect(dispatchCommand).toHaveBeenCalledWith(
      expect.objectContaining({
        type: "project.create",
        defaultModelSelection: expect.objectContaining({ provider: "claudeAgent" }),
      }),
    );
  });

  it("awaits an in-flight connect-time provider refresh before choosing the remote provider", async () => {
    storedSettings = {
      defaultProvider: "codex",
      defaultModel: "gpt-5.4",
      defaultEffort: "medium",
      providerOrder: [],
      hiddenProviders: [],
    };
    // Stale getConfig on disk claimed codex was available, while the live connect
    // refresh discovers only claudeAgent is installed.
    hostProviders = [status("codex", true), status("claudeAgent", true)];
    let resolveRefresh!: (value: { providers: ServerProviderStatus[] }) => void;
    const remoteHostId = sshHostId("b2c3d4e5");
    const queryClient = new QueryClient();
    const connectRefresh = refreshRemoteHostProviderStatuses(queryClient, remoteHostId, {
      api: {
        server: {
          refreshProviders: () =>
            new Promise((resolve) => {
              resolveRefresh = resolve;
            }),
          getConfig: async () =>
            ({
              cwd: "/srv",
              homeDir: "/home/dev",
              chatWorkspaceRoot: "/home/dev/Documents/Saint",
              studioWorkspaceRoot: "/home/dev/Documents/Saint/Studio",
              groupsWorkspaceRoot: "/home/dev/Documents/Saint/Groups",
              worktreesDir: "/home/dev/.saint-remote/worktrees",
              keybindingsConfigPath: "/home/dev/.saint-remote/keybindings.json",
              keybindings: [],
              issues: [],
              providers: [],
              availableEditors: [],
            }) satisfies ServerConfig,
        },
      } as never,
    });

    const createPromise = createHostThread(remoteHostId, projectId);
    resolveRefresh({
      providers: [
        status("codex", false) as ServerProviderStatus,
        status("claudeAgent", true) as ServerProviderStatus,
      ],
    });
    await Promise.all([connectRefresh, createPromise]);

    expect(dispatchCommand).toHaveBeenLastCalledWith(
      expect.objectContaining({
        type: "thread.create",
        modelSelection: expect.objectContaining({ provider: "claudeAgent" }),
      }),
    );
  });
});
