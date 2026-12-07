import { sshHostId } from "@saint/shared/hostId";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const mocks = vi.hoisted(() => ({
  cleanup: undefined as (() => void) | undefined,
  queryClient: {},
  onWorkspaceChange: vi.fn(),
  remoteApi: undefined as { projects: { onWorkspaceChange: ReturnType<typeof vi.fn> } } | undefined,
  localApi: undefined as { projects: { onWorkspaceChange: ReturnType<typeof vi.fn> } } | undefined,
}));

vi.mock("react", async () => {
  const actual = await vi.importActual<typeof import("react")>("react");
  return {
    ...actual,
    useMemo: <T>(factory: () => T) => factory(),
    useSyncExternalStore: <T>(_subscribe: unknown, getSnapshot: () => T) => getSnapshot(),
    useEffect: (effect: () => void | (() => void)) => {
      mocks.cleanup = effect() ?? undefined;
    },
  };
});

vi.mock("@tanstack/react-query", () => ({
  useQueryClient: () => mocks.queryClient,
}));

vi.mock("../hosts/hostApi", () => ({
  apiFor: () => mocks.remoteApi,
}));

vi.mock("../hosts/hostConnectionRegistry", () => ({
  hostConnections: {
    subscribe: () => () => undefined,
    peek: () => ({}),
  },
}));

vi.mock("../nativeApi", () => ({
  onNativeApiServerCapabilitiesChange: () => () => undefined,
  readLocalNativeApi: () => mocks.localApi,
  readNativeApiServerCapability: () => true,
}));

vi.mock("../wsTransportEvents", () => ({
  addHostWsTransportStateListener: () => () => undefined,
}));

vi.mock("../lib/workspaceRefreshBus", () => ({
  subscribeTerminalWorkspaceActivity: () => () => undefined,
}));

import { useWorkspaceChangeSubscription } from "./useWorkspaceChangeSubscription";

function installWindowGlobals() {
  const windowTarget = new EventTarget();
  Object.assign(windowTarget, {
    setTimeout: globalThis.setTimeout,
    clearTimeout: globalThis.clearTimeout,
  });
  const documentTarget = new EventTarget();
  Object.defineProperty(documentTarget, "hidden", {
    configurable: true,
    value: false,
    writable: true,
  });
  vi.stubGlobal("window", windowTarget);
  vi.stubGlobal("document", documentTarget);
}

describe("useWorkspaceChangeSubscription", () => {
  beforeEach(() => {
    installWindowGlobals();
    mocks.cleanup = undefined;
    mocks.onWorkspaceChange.mockReset().mockReturnValue(() => undefined);
    mocks.remoteApi = { projects: { onWorkspaceChange: mocks.onWorkspaceChange } };
    mocks.localApi = { projects: { onWorkspaceChange: mocks.onWorkspaceChange } };
  });

  afterEach(() => {
    mocks.cleanup?.();
    mocks.cleanup = undefined;
    vi.unstubAllGlobals();
  });

  it("sends explicit watchGit: false when omitted so Explorer never collides with Git/Diff on remote servers", () => {
    const remoteHostId = sshHostId("a1b2c3d4");
    useWorkspaceChangeSubscription({
      hostId: remoteHostId,
      cwd: "/remote/repo",
      directories: ["src\\", "apps/web/", ".", "src"],
      refreshExplorer: true,
      refreshGit: false,
    });

    expect(mocks.onWorkspaceChange).toHaveBeenCalledExactlyOnceWith(
      {
        cwd: "/remote/repo",
        directories: ["apps/web", "src"],
        watchGit: false,
      },
      expect.any(Function),
    );
  });

  it("sends explicit watchGit: true when git watching is requested", () => {
    const remoteHostId = sshHostId("a1b2c3d4");
    useWorkspaceChangeSubscription({
      hostId: remoteHostId,
      cwd: "/remote/repo",
      watchGit: true,
      refreshExplorer: false,
      refreshGit: true,
    });

    expect(mocks.onWorkspaceChange).toHaveBeenCalledExactlyOnceWith(
      {
        cwd: "/remote/repo",
        watchGit: true,
      },
      expect.any(Function),
    );
  });
});
