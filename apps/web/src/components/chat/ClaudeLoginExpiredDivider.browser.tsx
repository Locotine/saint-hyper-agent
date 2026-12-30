import "../../index.css";

import {
  TurnId,
  type ServerProviderStatus,
  type TerminalEvent,
  type TerminalOpenInput,
} from "@saint/contracts";
import { sshHostId } from "@saint/shared/hostId";
import { page } from "vitest/browser";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

const harness = vi.hoisted(() => ({
  refresh: vi.fn(),
  listeners: new Set<(event: TerminalEvent) => void>(),
  remote: undefined as unknown,
  refreshedHosts: [] as string[],
  config: {
    providers: [] as unknown[],
    cwd: "/tmp",
  },
  api: {
    terminal: {
      open: vi.fn(),
      write: vi.fn(async () => {}),
      resize: vi.fn(async () => {}),
      ackOutput: vi.fn(async () => {}),
      close: vi.fn(async () => {}),
      onEvent: vi.fn(),
    },
    shell: { openExternal: vi.fn(async () => {}) },
  },
}));

vi.mock("@tanstack/react-query", async (importOriginal) => {
  const queryClient = {
    invalidateQueries: vi.fn(async () => {}),
    getQueryData: () => harness.config,
  };
  return {
    ...(await importOriginal<typeof import("@tanstack/react-query")>()),
    useQueryClient: () => queryClient,
    useQuery: ({ queryKey }: { queryKey: readonly unknown[] }) => ({
      data: queryKey.some((part) => String(part).startsWith("ssh:"))
        ? harness.config
        : { providers: [], cwd: "/tmp" },
      isPending: false,
    }),
  };
});
vi.mock("~/appSettings", async (importOriginal) => {
  const original = await importOriginal<typeof import("~/appSettings")>();
  const settings = original.AppSettingsSchema.makeUnsafe({});
  return {
    ...original,
    useAppSettings: () => ({ settings, updateSettingsAndWait: async () => {} }),
  };
});
vi.mock("~/hooks/useProviderStatusRefresh", () => ({
  useRefreshProviderStatusesNow: (hostId = "local") => {
    harness.refreshedHosts.push(hostId);
    return harness.refresh;
  },
}));
vi.mock("~/nativeApi", () => ({
  readLocalNativeApi: () => harness.api,
  ensureLocalNativeApi: () => harness.api,
}));

vi.mock("~/hosts/hostApi", () => ({
  apiFor: (hostId: string) => (hostId === "local" ? harness.api : harness.remote),
}));

import { HostScope } from "~/hosts/hostScope";
import { hostStores } from "~/hosts/hostStores";
import { MessagesTimeline } from "./MessagesTimeline";
import { ClaudeLoginExpiredDivider } from "./ClaudeLoginExpiredDivider";

// The stored token is dead, yet the account still reads as signed in.
const claudeStatus: ServerProviderStatus = {
  provider: "claudeAgent",
  instanceId: "claudeAgent",
  driver: "claudeAgent",
  status: "ready",
  available: true,
  authStatus: "authenticated",
  checkedAt: "2026-12-22T12:00:00.000Z",
};

beforeEach(() => {
  harness.refresh.mockReset().mockResolvedValue([claudeStatus]);
  harness.api.terminal.open.mockReset().mockImplementation(async (input: TerminalOpenInput) => ({
    ...input,
    status: "running",
    history: "",
    pid: 1234,
    exitCode: null,
    exitSignal: null,
    updatedAt: "2026-12-22T12:00:00Z",
  }));
  harness.api.terminal.onEvent
    .mockReset()
    .mockImplementation((listener: (event: TerminalEvent) => void) => {
      harness.listeners.add(listener);
      return () => {
        harness.listeners.delete(listener);
      };
    });
});

afterEach(() => {
  harness.listeners.clear();
});

async function runLogin() {
  await page.getByRole("button", { name: "Run claude auth login", exact: true }).click();
  const dialog = page.getByRole("dialog");
  await expect.poll(() => harness.api.terminal.open.mock.calls.length).toBeGreaterThan(0);
  await expect.poll(() => dialog.element().querySelector(".xterm-screen")).not.toBeNull();
  const input = harness.api.terminal.open.mock.calls[0]![0] as TerminalOpenInput;
  const exit = (exitCode: number) => {
    for (const listener of harness.listeners) {
      listener({
        type: "exited",
        threadId: input.threadId,
        terminalId: "sign-in",
        exitCode,
        exitSignal: null,
        createdAt: "2026-12-22T12:00:10Z",
      });
    }
  };
  return { dialog, input, exit };
}

it("continues the task once the login command succeeds", async () => {
  const onContinue = vi.fn();
  await render(<ClaudeLoginExpiredDivider threadId={null} onContinue={onContinue} />);
  const { dialog, input, exit } = await runLogin();
  expect(input).toMatchObject({ providerAuthInstanceId: "claudeAgent" });

  exit(0);
  await expect.element(dialog.getByText(/^Signed in locally/u)).toBeVisible();
  expect(onContinue).not.toHaveBeenCalled();
  await dialog.getByRole("button", { name: "Close", exact: true }).click();
  await expect.poll(() => onContinue.mock.calls.length).toBe(1);
});

it("does not take the expired login for a new one while the command runs", async () => {
  const onContinue = vi.fn();
  await render(<ClaudeLoginExpiredDivider threadId={null} onContinue={onContinue} />);
  const { dialog } = await runLogin();
  expect(dialog.getByRole("button", { name: "Check authentication" }).elements()).toHaveLength(0);
  await dialog.getByRole("button", { name: "Cancel / close", exact: true }).click();
  await expect.poll(() => page.getByRole("dialog").elements().length).toBe(0);
  expect(onContinue).not.toHaveBeenCalled();
});

it("leaves the task stopped when the login command fails", async () => {
  const onContinue = vi.fn();
  await render(<ClaudeLoginExpiredDivider threadId={null} onContinue={onContinue} />);
  const { dialog, exit } = await runLogin();

  exit(1);
  await expect.element(dialog.getByText(/^The sign-in stopped before it finished/u)).toBeVisible();
  await dialog.getByRole("button", { name: "Close", exact: true }).click();
  await expect.poll(() => page.getByRole("dialog").elements().length).toBe(0);
  expect(onContinue).not.toHaveBeenCalled();
  await expect
    .element(page.getByRole("button", { name: "Run claude auth login", exact: true }))
    .toBeEnabled();
});

it("offers no command on an older failure the task already moved past", async () => {
  await render(<ClaudeLoginExpiredDivider threadId={null} />);
  await expect.element(page.getByText("Claude login expired")).toBeVisible();
  expect(page.getByRole("button").elements()).toHaveLength(0);
});

it("signs in on the chat's host with that host's account, folder and terminal", async () => {
  const hostId = sshHostId("a1b2c3d4");
  const listeners = new Set<(event: TerminalEvent) => void>();
  const terminal = {
    ...harness.api.terminal,
    open: vi.fn(async (input: TerminalOpenInput) => ({
      ...input,
      status: "running",
      history: "",
      pid: 1,
      exitCode: null,
      exitSignal: null,
      updatedAt: "2026-12-22T12:00:00Z",
    })),
    close: vi.fn(async () => {}),
    onEvent: (listener: (event: TerminalEvent) => void) => {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
  };
  harness.remote = { ...harness.api, terminal };
  harness.config = {
    providers: [{ ...claudeStatus, displayName: "Server Claude" }],
    cwd: "/srv/app",
  };
  harness.refresh.mockResolvedValue(harness.config.providers);
  harness.refreshedHosts.length = 0;
  hostStores.setStatus(hostId, "live");
  harness.api.terminal.close.mockClear();
  const onContinue = vi.fn(async () => true);
  const turnId = TurnId.makeUnsafe("turn-1");

  await render(
    <HostScope hostId={hostId}>
      <MessagesTimeline
        hasMessages
        isWorking={false}
        activeTurnInProgress={false}
        activeTurnStartedAt={null}
        timelineEntries={[
          {
            id: "failure",
            kind: "work",
            createdAt: "2026-12-22T12:00:00.000Z",
            entry: {
              id: "failure",
              turnId,
              createdAt: "2026-12-22T12:00:00.000Z",
              label: "Turn failed",
              tone: "error",
              turnFailure: { cause: "auth", message: "Login expired", loginExpired: true },
            },
          },
        ]}
        recoverableTurnId={turnId}
        onContinueFailedTurn={onContinue}
        turnDiffSummaryByAssistantMessageId={new Map()}
        nowIso="2026-12-22T12:00:01.000Z"
        expandedWorkGroups={{}}
        onToggleWorkGroup={() => {}}
        onOpenTurnDiff={() => {}}
        revertTurnCountByUserMessageId={new Map()}
        onRevertUserMessage={() => {}}
        isRevertingCheckpoint={false}
        onImageExpand={() => {}}
        markdownCwd={undefined}
        resolvedTheme="dark"
        timestampFormat="locale"
        workspaceRoot={undefined}
      />
    </HostScope>,
  );
  await page.getByRole("button", { name: "Run claude auth login", exact: true }).click();
  const dialog = page.getByRole("dialog");
  await expect.element(dialog.getByText("Sign in to Server Claude")).toBeVisible();
  await expect.poll(() => terminal.open.mock.calls.length).toBeGreaterThan(0);
  const input = terminal.open.mock.calls[0]![0];
  expect(input).toMatchObject({ cwd: "/srv/app", providerAuthInstanceId: "claudeAgent" });

  for (const listener of listeners) {
    listener({
      type: "exited",
      threadId: input.threadId,
      terminalId: "sign-in",
      exitCode: 0,
      exitSignal: null,
      createdAt: "2026-12-22T12:00:10Z",
    });
  }
  await expect.element(dialog.getByText(/^Signed in on the host/u)).toBeVisible();
  expect(new Set(harness.refreshedHosts)).toEqual(new Set([hostId]));
  await dialog.getByRole("button", { name: "Close", exact: true }).click();
  await expect.poll(() => onContinue.mock.calls.length).toBe(1);
  expect(terminal.close).toHaveBeenCalled();
  expect(harness.api.terminal.open).not.toHaveBeenCalled();
  expect(harness.api.terminal.close).not.toHaveBeenCalled();
});
