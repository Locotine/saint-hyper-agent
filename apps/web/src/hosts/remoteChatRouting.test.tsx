// FILE: remoteChatRouting.test.tsx
// Purpose: Actions inside a connected host's chat must use that host's API, store and accounts,
//          never this computer's.
// Layer: Web host connections tests

import {
  DEFAULT_SERVER_SETTINGS_VIEW,
  ThreadId,
  type ServerProviderStatus,
} from "@saint/contracts";
import { LOCAL_HOST_ID, scopeThread, sshHostId, type HostId } from "@saint/shared/hostId";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { isValidElement, type ReactElement, type ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const hostA = sshHostId("a1b2c3d4");

const mocks = vi.hoisted(() => {
  const server = () => ({
    automation: { resolveProposal: vi.fn(), list: vi.fn() },
    orchestration: { dispatchCommand: vi.fn(async () => ({ sequence: 1 })) },
    shell: { openInEditor: vi.fn() },
  });
  return {
    local: server(),
    remote: server(),
    openInEditor: vi.fn(async () => undefined),
    buttons: [] as Array<{ children?: unknown; onClick?: () => void }>,
  };
});

vi.mock("~/nativeApi", () => ({
  readLocalNativeApi: () => mocks.local,
  ensureLocalNativeApi: () => mocks.local,
}));
vi.mock("./hostApi", () => ({
  apiFor: (hostId: HostId) => (hostId === LOCAL_HOST_ID ? mocks.local : mocks.remote),
}));
vi.mock("~/editorPreferences", async (importOriginal) => ({
  ...(await importOriginal<typeof import("~/editorPreferences")>()),
  openInPreferredEditor: mocks.openInEditor,
}));
vi.mock("~/components/ui/button", async (importOriginal) => ({
  ...(await importOriginal<typeof import("~/components/ui/button")>()),
  Button: (props: { children?: unknown; onClick?: () => void }) => {
    mocks.buttons.push(props);
    return null;
  },
}));
vi.mock("~/components/chat/deferredChatMount", () => ({ scheduleDeferredChatMount: vi.fn() }));
// A dialog renders its content in a portal, which a server render leaves out.
vi.mock("~/components/ui/dialog", () => {
  const Slot = ({ children }: { children?: ReactNode }) => children;
  return {
    Dialog: Slot,
    DialogDescription: Slot,
    DialogFooter: Slot,
    DialogHeader: Slot,
    DialogPanel: Slot,
    DialogPopup: Slot,
    DialogTitle: Slot,
  };
});

import { AutomationProposalActions } from "~/components/automation/AutomationProposalActions";
import { InlineMentionChip } from "~/components/chat/InlineMentionChip";
import { TimelineWorkEntryRow } from "~/components/chat/TimelineWorkEntryRow";
import { PullRequestThreadDialog } from "~/components/PullRequestThreadDialog";
import type { GitHubItemAgentTarget } from "~/components/pullRequest/githubItemAgentContext";
import { useHostThreadSidechatAsk } from "~/components/pullRequest/useHostThreadSidechatAsk";
import { useComposerDraftStore } from "~/composerDraftStore";
import { useComposerSlashCommands } from "~/hooks/useComposerSlashCommands";
import { useHostAutomationsByThread } from "~/hooks/useHostAutomations";
import { useUsageProviderInstances } from "~/hooks/useUsageProviderInstances";
import { gitResolvePullRequestQueryOptions } from "~/lib/gitReactQuery";
import { serverConfigQueryOptions, serverQueryKeys } from "~/lib/serverReactQuery";
import { WorkspaceFileOpenerContext, type WorkspaceFileOpener } from "~/lib/workspaceFileOpener";
import { makeThread } from "~/storeTestFixtures";
import { HostScope } from "./hostScope";
import { hostStores } from "./hostStores";

function client() {
  return new QueryClient({ defaultOptions: { queries: { retry: false } } });
}

/** Renders on a host and hands back what `use` returned during the render. */
function onHost<T>(hostId: HostId, use: () => T, queryClient = client()): T {
  const seen: { current?: T } = {};
  function Probe() {
    seen.current = use();
    return null;
  }
  renderToStaticMarkup(
    <QueryClientProvider client={queryClient}>
      <HostScope hostId={hostId}>
        <Probe />
      </HostScope>
    </QueryClientProvider>,
  );
  return seen.current as T;
}

function findHandler(node: unknown, name: string): ((...args: unknown[]) => void) | undefined {
  if (Array.isArray(node)) {
    for (const child of node) {
      const found = findHandler(child, name);
      if (found) return found;
    }
    return undefined;
  }
  if (!isValidElement(node)) return undefined;
  const props = node.props as Record<string, unknown>;
  const handler = props[name];
  if (typeof handler === "function") return handler as (...args: unknown[]) => void;
  return findHandler(props.children, name);
}

beforeEach(() => {
  vi.clearAllMocks();
  // The dialog's focus effect names the window's `open`.
  vi.stubGlobal("open", vi.fn());
  mocks.buttons.length = 0;
});
afterEach(() => vi.unstubAllGlobals());

describe.each<{ hostId: HostId; used: typeof mocks.local; unused: typeof mocks.local }>([
  { hostId: LOCAL_HOST_ID, used: mocks.local, unused: mocks.remote },
  { hostId: hostA, used: mocks.remote, unused: mocks.local },
])("on $hostId", ({ hostId, used, unused }) => {
  it("/rename <title> renames the thread on the chat's host", async () => {
    const run = onHost(hostId, () =>
      useComposerSlashCommands({
        activeThread: makeThread(),
        isServerThread: true,
        isLocalDraftThread: false,
        providerNativeCommands: [],
        sidechatTargetProviders: [],
        selectedProvider: "codex",
        selectedModelSelection: { provider: "codex", model: "gpt-5" },
        threadId: ThreadId.makeUnsafe("thread-1"),
        editorActions: { clearComposerSlashDraft: vi.fn() },
      } as unknown as Parameters<typeof useComposerSlashCommands>[0]),
    ).handleStandaloneSlashCommand;

    await run("/rename New title");

    await vi.waitFor(() =>
      expect(used.orchestration.dispatchCommand).toHaveBeenCalledWith(
        expect.objectContaining({ type: "thread.meta.update", title: "New title" }),
      ),
    );
    expect(unused.orchestration.dispatchCommand).not.toHaveBeenCalled();
  });

  it("resolves an automation proposal on the chat's host", async () => {
    used.automation.resolveProposal.mockResolvedValue({
      definition: { proposalState: "accepted" },
    });
    renderToStaticMarkup(
      <QueryClientProvider client={client()}>
        <HostScope hostId={hostId}>
          <AutomationProposalActions automationId="automation-1" />
        </HostScope>
      </QueryClientProvider>,
    );

    mocks.buttons.find((button) => button.children === "Accept")?.onClick?.();

    await vi.waitFor(() =>
      expect(used.automation.resolveProposal).toHaveBeenCalledWith({
        automationId: "automation-1",
        resolution: "accepted",
      }),
    );
    expect(unused.automation.resolveProposal).not.toHaveBeenCalled();
  });

  it("asks in the side chat found on the chat's host and seeds that host's draft", () => {
    const hostThreadId = ThreadId.makeUnsafe("main-thread");
    const sidechatId = ThreadId.makeUnsafe(`sidechat-${hostId === LOCAL_HOST_ID ? "l" : "r"}`);
    hostStores.get(hostId).setState({
      threadIds: [sidechatId],
      sidebarThreadSummaryById: {
        [sidechatId]: { ...makeThread({ id: sidechatId }), sidechatSourceThreadId: hostThreadId },
      } as never,
    });
    const { ask } = onHost(hostId, () => useHostThreadSidechatAsk(hostThreadId));

    vi.stubGlobal("window", {});
    ask?.({
      source: {
        itemKind: "pullRequest",
        repository: "acme/app",
        number: 7,
        title: "Fix it",
        url: "https://github.com/acme/app/pull/7",
      },
    } as unknown as GitHubItemAgentTarget);

    const drafts = useComposerDraftStore.getState().draftsByThreadId;
    expect(drafts[scopeThread(hostId, sidechatId)]?.pullRequestContexts).toHaveLength(1);
    const otherHostId = hostId === LOCAL_HOST_ID ? hostA : LOCAL_HOST_ID;
    expect(drafts[scopeThread(otherHostId, sidechatId)]).toBeUndefined();
  });

  it("reads the pull request dialog's preview from the chat's host", () => {
    const queryClient = client();
    const seed = (seedHostId: HostId, title: string) =>
      queryClient.setQueryData(
        gitResolvePullRequestQueryOptions({ cwd: "/repo", reference: "7", hostId: seedHostId })
          .queryKey,
        {
          pullRequest: {
            number: 7,
            title,
            url: "https://github.com/acme/app/pull/7",
            baseBranch: "main",
            headBranch: "fix",
            state: "open",
          },
        } as never,
      );
    seed(LOCAL_HOST_ID, "Local PR");
    seed(hostA, "Host PR");

    const markup = renderToStaticMarkup(
      <QueryClientProvider client={queryClient}>
        <HostScope hostId={hostId}>
          <PullRequestThreadDialog
            open
            cwd="/repo"
            initialReference="7"
            onOpenChange={vi.fn()}
            onPrepared={vi.fn()}
          />
        </HostScope>
      </QueryClientProvider>,
    );

    expect(markup).toContain(hostId === LOCAL_HOST_ID ? "Local PR" : "Host PR");
    expect(markup).not.toContain(hostId === LOCAL_HOST_ID ? "Host PR" : "Local PR");
  });
});

describe("file references", () => {
  const opener: WorkspaceFileOpener = { openFile: () => false };
  const rowElement = () =>
    (
      TimelineWorkEntryRow as unknown as { type: (props: Record<string, unknown>) => ReactElement }
    ).type({
      workEntry: {
        id: "read",
        createdAt: new Date(0).toISOString(),
        label: "Read",
        tone: "tool",
        toolName: "Read",
        detail: "/etc/app/config.ts",
      },
      chatMetaFontSizePx: 12,
      density: "default",
      markdownCwd: undefined,
      onImageExpand: () => undefined,
      timestampFormat: "locale",
    });
  const chipElement = () => InlineMentionChip({ path: "/etc/app/config.ts", theme: "dark" });

  function activate(hostId: HostId, render: () => ReactElement, handler: string) {
    const element: { current?: ReactElement } = {};
    function Probe() {
      element.current = render();
      return null;
    }
    renderToStaticMarkup(
      <QueryClientProvider client={client()}>
        <WorkspaceFileOpenerContext.Provider value={opener}>
          <HostScope hostId={hostId}>
            <Probe />
          </HostScope>
        </WorkspaceFileOpenerContext.Provider>
      </QueryClientProvider>,
    );
    const open = findHandler(element.current, handler);
    expect(open).toBeTypeOf("function");
    open?.({ preventDefault: () => undefined, stopPropagation: () => undefined });
  }

  it.each([
    { name: "mention chip", render: chipElement, handler: "onClick" },
    { name: "file-read row", render: rowElement, handler: "onOpen" },
  ])("never opens a remote $name in this computer's editor", ({ render, handler }) => {
    activate(hostA, render, handler);
    expect(mocks.openInEditor).not.toHaveBeenCalled();

    activate(LOCAL_HOST_ID, render, handler);
    expect(mocks.openInEditor).toHaveBeenCalledExactlyOnceWith(mocks.local, "/etc/app/config.ts");
  });
});

describe("useHostAutomationsByThread", () => {
  it("groups a host's automations by thread and never reads this computer's", () => {
    const queryClient = client();
    const threadId = ThreadId.makeUnsafe("thread-1");
    const definition = { id: "automation-1", name: "Daily", targetThreadId: threadId };
    for (const hostId of [LOCAL_HOST_ID, hostA] as const) {
      const query = () => onHost(hostId, () => useHostAutomationsByThread(hostId), queryClient);
      query();
    }
    const entries = queryClient.getQueryCache().getAll();
    const remote = entries.find((entry) => entry.queryKey.includes(hostA));
    const local = entries.find((entry) => entry.queryKey.includes(LOCAL_HOST_ID));
    expect(local?.options).toMatchObject({ enabled: false });
    expect(remote?.options).toMatchObject({ enabled: true });

    queryClient.setQueryData(remote!.queryKey, {
      definitions: [{ ...definition, mode: "heartbeat" }],
      runs: [],
    });
    const byThread = onHost(hostA, () => useHostAutomationsByThread(hostA), queryClient);
    expect(byThread?.get(threadId)?.map((entry) => entry.id)).toEqual(["automation-1"]);
  });
});

describe("useUsageProviderInstances", () => {
  const status = (overrides: Partial<ServerProviderStatus>): ServerProviderStatus => ({
    provider: "codex",
    driver: "codex",
    instanceId: "codex",
    status: "ready",
    available: true,
    authStatus: "authenticated",
    checkedAt: "2026-07-20T00:00:00.000Z",
    ...overrides,
  });

  function accounts(hostId: HostId, providers?: ServerProviderStatus[]) {
    const queryClient = client();
    queryClient.setQueryData(serverQueryKeys.settings(), {
      ...DEFAULT_SERVER_SETTINGS_VIEW,
      providerInstances: {
        codex: { driver: "codex", displayName: "Personal" },
        codex_home: { driver: "codex", displayName: "Home" },
      },
    });
    if (providers) {
      queryClient.setQueryData(serverConfigQueryOptions(hostId).queryKey, { providers } as never);
    }
    return onHost(hostId, () => useUsageProviderInstances(hostId), queryClient).filter(
      (instance) => instance.enabled,
    );
  }

  it("lists this computer's accounts from its settings", () => {
    expect(accounts(LOCAL_HOST_ID).map((account) => account.instanceId)).toEqual(
      expect.arrayContaining(["codex", "codex_home"]),
    );
  });

  it("lists a host's own accounts, and only a chosen name as a name", () => {
    expect(
      accounts(hostA, [
        status({ instanceId: "codex", displayName: "Codex" }),
        status({ instanceId: "codex_server", displayName: "Server" }),
        status({
          provider: "claudeAgent",
          driver: "claudeAgent",
          instanceId: "claudeAgent",
          enabled: false,
        }),
      ]).map(({ instanceId, displayName, raw }) => ({ instanceId, displayName, raw })),
    ).toEqual([
      { instanceId: "codex", displayName: "Codex", raw: { driver: "codex" } },
      {
        instanceId: "codex_server",
        displayName: "Server",
        raw: { driver: "codex", displayName: "Server" },
      },
    ]);
  });

  it("shows no local account name for a host that has not reported yet", () => {
    expect(accounts(hostA).map(({ instanceId, displayName }) => [instanceId, displayName])).toEqual(
      expect.arrayContaining([["codex", "Codex"]]),
    );
    expect(accounts(hostA).some((account) => account.instanceId === "codex_home")).toBe(false);
  });
});
