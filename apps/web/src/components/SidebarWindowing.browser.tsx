// FILE: SidebarWindowing.browser.tsx
// Purpose: A large imported workspace mounts, and polls Git for, only the projects, Activity rows
//          and Kanban columns near the viewport, without moving anything the user sees.
// Layer: Full-app browser test
// Exports: none

import "../index.css";

import {
  COMPUTER_WS_METHODS,
  DEVICE_WS_METHODS,
  ORCHESTRATION_WS_METHODS,
  ProjectId,
  ThreadId,
  TurnId,
  UI_SYNC_WS_METHODS,
  WS_METHODS,
  type OrchestrationReadModel,
} from "@saint/contracts";
import { scopeLocalThread } from "@saint/shared/hostId";
import { RouterProvider, createMemoryHistory } from "@tanstack/react-router";
import { HttpResponse, http, ws } from "msw";
import { setupWorker } from "msw/browser";
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";
import { page } from "vitest/browser";

import { gitQueryKeys } from "../lib/gitReactQuery";
import { useNestedThreadsStore } from "../nestedThreadsStore";
import { getRouter } from "../router";
import { useStore } from "../store";
import {
  createShellSnapshotFromReadModel,
  flattenEffectRpcRequestPayload,
  readEffectRpcClientMessage,
  sendEffectRpcChunk,
  sendEffectRpcExit,
} from "../test/effectRpcWebSocketMock";
import {
  acknowledgeStartupAnnouncementsForTest,
  createBrowserTestServerConfig,
  createBrowserTestServerSettings,
  createFullscreenTestHost,
} from "../test/browserHarness";
import { resetThreadDetailResumeCursorsForTests } from "../threadDetailResumeCursors";
import { resetWsNativeApiForTest } from "../wsNativeApi";
// Pre-transform the compiler-heavy component before the first hydration deadline.
import "./ChatView";
import { persistSidebarUiState, readSidebarUiState } from "./Sidebar.uiState";
import { SidebarSortableProjects } from "./SidebarSortableProjects";
import { SidebarProvider } from "./ui/sidebar";

const NOW_ISO = "2026-03-04T12:00:00.000Z";
const PROJECT_ID = ProjectId.makeUnsafe("project-windowing-test");
const THREAD_ID = ThreadId.makeUnsafe("thread-windowing-test");
const serverConfig = createBrowserTestServerConfig(NOW_ISO);

type ThreadFixture = OrchestrationReadModel["threads"][number];

const BASE_PROJECT: OrchestrationReadModel["projects"][number] = {
  id: PROJECT_ID,
  kind: "project",
  title: "Project",
  workspaceRoot: "/repo/project",
  defaultModelSelection: { provider: "codex", model: "gpt-5" },
  scripts: [],
  createdAt: NOW_ISO,
  updatedAt: NOW_ISO,
  deletedAt: null,
};
const BASE_THREAD: ThreadFixture = {
  id: THREAD_ID,
  projectId: PROJECT_ID,
  title: "Root test thread",
  modelSelection: { provider: "codex", model: "gpt-5" },
  interactionMode: "default",
  runtimeMode: "full-access",
  envMode: "local",
  branch: "main",
  worktreePath: null,
  latestTurn: null,
  createdAt: NOW_ISO,
  updatedAt: NOW_ISO,
  deletedAt: null,
  handoff: null,
  messages: [],
  activities: [],
  proposedPlans: [],
  checkpoints: [],
  session: null,
};

let snapshot: OrchestrationReadModel;

function importedThread(index: number, row: number | string): ThreadFixture {
  return {
    ...BASE_THREAD,
    id: ThreadId.makeUnsafe(`imported-${index}-${row}`),
    projectId: ProjectId.makeUnsafe(`imported-${index}`),
    title: `Thread ${index}-${row}`,
    envMode: "worktree",
    worktreePath: `/checkout/${index}`,
  };
}

/** Project 0 holds the open thread; every third project has two threads, the others one. */
function seedImportedProjects(count: number, extraThreads: readonly ThreadFixture[] = []) {
  const projects = Array.from({ length: count }, (_, index) =>
    index === 0
      ? BASE_PROJECT
      : {
          ...BASE_PROJECT,
          id: ProjectId.makeUnsafe(`imported-${index}`),
          workspaceRoot: `/fixture/${index}`,
          title: `Workspace ${index}`,
        },
  );
  const threads = projects.flatMap((_, index) =>
    index === 0
      ? [BASE_THREAD]
      : Array.from({ length: index % 3 === 2 ? 2 : 1 }, (_, row) => importedThread(index, row)),
  );
  snapshot = {
    snapshotSequence: 1,
    spaces: [],
    projects,
    threads: [...threads, ...extraThreads],
    updatedAt: NOW_ISO,
  };
  return projects;
}

function resolveWsRpc(tag: string, body: Readonly<Record<string, unknown>>): unknown {
  switch (tag) {
    case ORCHESTRATION_WS_METHODS.getShellSnapshot:
      return createShellSnapshotFromReadModel(snapshot);
    case ORCHESTRATION_WS_METHODS.getSnapshot:
      return snapshot;
    case ORCHESTRATION_WS_METHODS.getThreadDetailSnapshot: {
      const thread = snapshot.threads.find((entry) => entry.id === body.threadId);
      return thread ? { snapshotSequence: snapshot.snapshotSequence, thread } : null;
    }
    case ORCHESTRATION_WS_METHODS.replayEvents:
      return [];
    case WS_METHODS.serverGetSettings:
      return createBrowserTestServerSettings(NOW_ISO);
    case WS_METHODS.serverGetConfig:
      return serverConfig;
    case WS_METHODS.projectsListDevServers:
      return { servers: [] };
    case WS_METHODS.projectsDiscoverScripts:
      return { targets: [] };
    case WS_METHODS.projectsSearchEntries:
      return { entries: [], truncated: false };
    case WS_METHODS.automationList:
      return { definitions: [], runs: [] };
    case WS_METHODS.todoList:
      return { todos: [] };
    case WS_METHODS.gitListBranches:
      return {
        isRepo: true,
        hasOriginRemote: true,
        branches: [{ name: "main", current: true, isDefault: true, worktreePath: null }],
      };
    case WS_METHODS.gitStatus:
      return {
        branch: "main",
        hasWorkingTreeChanges: false,
        workingTree: { files: [], insertions: 0, deletions: 0 },
        hasUpstream: true,
        aheadCount: 0,
        behindCount: 0,
        pr: null,
      };
    default:
      return {};
  }
}

// Infinite subscriptions with nothing to say: an Exit would read as the socket dying.
const SILENT_STREAMS = new Set<string>([
  WS_METHODS.subscribeServerProviderStatuses,
  WS_METHODS.subscribeServerSettings,
  WS_METHODS.subscribeServerKeepAwake,
  WS_METHODS.subscribeTerminalEvents,
  WS_METHODS.subscribeOrchestrationDomainEvents,
  WS_METHODS.subscribeProjectDevServerEvents,
  WS_METHODS.subscribeAutomationEvents,
  WS_METHODS.subscribeTodoEvents,
  UI_SYNC_WS_METHODS.subscribe,
  DEVICE_WS_METHODS.subscribeEvents,
  COMPUTER_WS_METHODS.subscribeEvents,
]);

const worker = setupWorker(
  ws.link(/ws(s)?:\/\/.*/).addEventListener("connection", ({ client }) => {
    client.addEventListener("message", (event) => {
      if (typeof event.data !== "string") return;
      const parsed = readEffectRpcClientMessage(client, event.data);
      if (parsed.kind !== "request") return;
      const { request } = parsed;
      const body = flattenEffectRpcRequestPayload(request.tag, request.payload);
      const method = body._tag;
      if (SILENT_STREAMS.has(method)) return;
      if (method === ORCHESTRATION_WS_METHODS.subscribeShell) {
        sendEffectRpcChunk(client, request.id, {
          kind: "snapshot",
          snapshot: createShellSnapshotFromReadModel(snapshot),
        });
      } else if (method === WS_METHODS.subscribeServerLifecycle) {
        sendEffectRpcChunk(client, request.id, {
          type: "welcome",
          payload: {
            cwd: "/repo/project",
            projectName: "Project",
            bootstrapProjectId: PROJECT_ID,
            bootstrapThreadId: THREAD_ID,
          },
        });
      } else if (method === WS_METHODS.subscribeServerConfig) {
        sendEffectRpcChunk(client, request.id, { type: "snapshot", config: serverConfig });
      } else if (method === ORCHESTRATION_WS_METHODS.subscribeThread) {
        const thread = snapshot.threads.find((entry) => entry.id === body.threadId);
        if (!thread) return;
        sendEffectRpcChunk(client, request.id, {
          kind: "snapshot",
          snapshot: { snapshotSequence: snapshot.snapshotSequence, thread },
        });
      } else {
        sendEffectRpcExit(client, request.id, resolveWsRpc(method, body));
      }
    });
  }),
  http.get("*/attachments/:attachmentId", () => new HttpResponse(null, { status: 204 })),
  http.get("*/api/project-favicon", () => new HttpResponse(null, { status: 204 })),
);

async function mountApp(initialPath = `/${THREAD_ID}`) {
  const host = createFullscreenTestHost();
  const router = getRouter(createMemoryHistory({ initialEntries: [initialPath] }));
  const screen = await render(<RouterProvider router={router} />, { container: host });
  const cleanup = async () => {
    await screen.unmount();
    host.remove();
  };
  try {
    await vi.waitFor(() => expect(useStore.getState().threadsHydrated).toBe(true), {
      timeout: 60_000,
      interval: 16,
    });
  } catch (cause) {
    await cleanup();
    throw cause;
  }
  return { cache: router.options.context.queryClient.getQueryCache(), cleanup };
}

type QueryCache = Awaited<ReturnType<typeof mountApp>>["cache"];

const activeQueries = (cache: QueryCache, ...queryKey: string[]) =>
  cache.findAll({ queryKey, type: "active" }).length;
const pollsCheckout = (cache: QueryCache, index: number) =>
  cache.find({ queryKey: gitQueryKeys.status(`/checkout/${index}`) })?.isActive() ?? false;

const projectHeader = (index: number) =>
  document.querySelector<HTMLButtonElement>(
    `[data-project-hover-anchor="imported-${index}"] [data-sidebar="menu-button"]`,
  );

/** Drags a project's header up onto the one above it, the way the pointer sensor sees it. */
async function dragHeaderUp(source: HTMLElement, target: HTMLElement) {
  const from = source.getBoundingClientRect();
  const to = target.getBoundingClientRect();
  const pointer = (type: string, clientY: number) =>
    source.dispatchEvent(
      new PointerEvent(type, {
        bubbles: true,
        isPrimary: true,
        pointerType: "mouse",
        button: 0,
        buttons: type === "pointerup" ? 0 : 1,
        clientX: from.left + 30,
        clientY,
      }),
    );
  pointer("pointerdown", from.top + 12);
  pointer("pointermove", from.top + 2);
  await vi.waitFor(() => expect(source.getAttribute("aria-pressed")).toBe("true"));
  pointer("pointermove", to.top + 12);
  await vi.waitFor(() =>
    expect(target.closest("[data-window-key]")?.querySelector(".ring-1")).toBeTruthy(),
  );
  pointer("pointerup", to.top + 12);
}

async function waitForProjectList() {
  const list = await vi.waitFor(() => {
    const element = projectHeader(1)?.closest<HTMLElement>("ul");
    if (!element) throw new Error("Waiting for the project list");
    return element;
  });
  return { list, viewport: list.closest<HTMLElement>('[data-slot="scroll-area-viewport"]')! };
}

describe("large workspaces", () => {
  const viewportSize = [window.innerWidth, window.innerHeight] as const;

  beforeAll(async () => {
    await worker.start({
      onUnhandledRequest: "bypass",
      quiet: true,
      serviceWorker: { url: "/mockServiceWorker.js" },
    });
  });

  afterAll(async () => {
    await resetWsNativeApiForTest();
    await worker.stop();
  });

  beforeEach(async () => {
    await resetWsNativeApiForTest();
    document.body.innerHTML = "";
    localStorage.clear();
    acknowledgeStartupAnnouncementsForTest(serverConfig);
    resetThreadDetailResumeCursorsForTests();
    useStore.setState(useStore.getInitialState(), true);
    useNestedThreadsStore.setState({ openThreadIds: [] });
    await page.viewport(1280, 820);
  });

  afterEach(async () => {
    document.body.innerHTML = "";
    useStore.setState(useStore.getInitialState(), true);
    useNestedThreadsStore.setState({ openThreadIds: [] });
    await page.viewport(...viewportSize);
  });

  it("scrolls and reorders 936 projects while only the nearby ones mount and poll", async () => {
    localStorage.setItem(
      "saint:app-settings:v1",
      JSON.stringify({ sidebarProjectSortOrder: "manual" }),
    );
    const projects = seedImportedProjects(936);
    const { cache, cleanup } = await mountApp();
    try {
      const { list, viewport } = await waitForProjectList();
      await vi.waitFor(() => expect(pollsCheckout(cache, 1)).toBe(true));
      expect(pollsCheckout(cache, 935)).toBe(false);
      expect(list.querySelectorAll("[data-project-hover-anchor]").length).toBeLessThan(40);
      expect(list.querySelectorAll("[data-thread-hover-anchor]").length).toBeLessThan(60);
      expect(activeQueries(cache, "git", "status")).toBeLessThan(45);
      expect(projectHeader(935)).toBeNull();

      const listHeight = list.offsetHeight;
      const focused = projectHeader(2)!;
      focused.focus();
      viewport.scrollTop = viewport.scrollHeight;
      await vi.waitFor(() => {
        expect(projectHeader(935)).toBeTruthy();
        expect(pollsCheckout(cache, 935)).toBe(true);
        expect(pollsCheckout(cache, 1)).toBe(false);
      });
      expect(list.offsetHeight).toBe(listHeight);
      expect(document.activeElement).toBe(focused);
      expect(projectHeader(1)).toBeNull();
      focused.blur();
      await vi.waitFor(() => expect(projectHeader(2)).toBeNull());

      await dragHeaderUp(projectHeader(934)!, projectHeader(933)!);
      await vi.waitFor(() => expect(useStore.getState().projects[933]?.id).toBe(projects[934]!.id));
    } finally {
      await cleanup();
    }
  });

  it("mounts and drags every project of a list that sets no window, as a remote host's does", async () => {
    const projectIds = Array.from({ length: 60 }, (_, index) =>
      ProjectId.makeUnsafe(`remote-${index}`),
    );
    const onDragEnd = vi.fn();
    const screen = await render(
      <SidebarProvider>
        <SidebarSortableProjects
          projectIds={projectIds}
          className="gap-3"
          onDragStart={() => {}}
          onDragEnd={onDragEnd}
          onDragCancel={() => {}}
          renderProject={(projectId, handle) => (
            <button
              type="button"
              className="h-7 w-full"
              data-testid={projectId}
              ref={handle.setActivatorNodeRef}
              {...handle.attributes}
              {...handle.listeners}
            >
              {projectId}
            </button>
          )}
        />
      </SidebarProvider>,
    );
    try {
      const button = (index: number) =>
        screen.container.querySelector<HTMLElement>(`[data-testid="remote-${index}"]`)!;
      expect(screen.container.querySelectorAll("[data-testid^='remote-']")).toHaveLength(60);
      // A window resize cancels a drag, and beforeEach's viewport change reports one a frame later.
      await new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)));
      await dragHeaderUp(button(2), button(1));
      await vi.waitFor(() => expect(onDragEnd).toHaveBeenCalledTimes(1));
      const event = onDragEnd.mock.calls[0]![0];
      expect([event.active.id, event.over.id]).toEqual(["remote-2", "remote-1"]);
    } finally {
      await screen.unmount();
    }
  });

  it("looks for run scripts only once a project's menu opens", async () => {
    seedImportedProjects(100);
    const { cache, cleanup } = await mountApp();
    try {
      await waitForProjectList();
      await vi.waitFor(() => expect(pollsCheckout(cache, 1)).toBe(true));
      expect(activeQueries(cache, "projects", "discover-scripts")).toBe(0);
      projectHeader(1)!.dispatchEvent(
        new MouseEvent("contextmenu", { bubbles: true, clientX: 80, clientY: 200 }),
      );
      await vi.waitFor(() =>
        expect(activeQueries(cache, "projects", "discover-scripts", "/fixture/1")).toBe(1),
      );
      expect(activeQueries(cache, "projects", "discover-scripts")).toBe(1);
    } finally {
      await cleanup();
    }
  });

  it("holds the exact height of collapsed, paged and nested projects it has not mounted", async () => {
    const child = (index: number, row: string): ThreadFixture => ({
      ...importedThread(index, row),
      parentThreadId: ThreadId.makeUnsafe(`imported-${index}-0`),
    });
    seedImportedProjects(80, [
      child(60, "child"),
      child(63, "child-a"),
      child(63, "child-b"),
      ...Array.from({ length: 12 }, (_, row) => importedThread(66, `extra-${row}`)),
    ]);
    useNestedThreadsStore.setState({
      openThreadIds: [scopeLocalThread(ThreadId.makeUnsafe("imported-63-0"))],
    });
    const { cleanup } = await mountApp();
    try {
      const { list, viewport } = await waitForProjectList();
      useStore.getState().setProjectExpanded(ProjectId.makeUnsafe("imported-69"), false);
      const watched = [59, 60, 63, 66, 69];
      const slot = (index: number) =>
        list.querySelector<HTMLElement>(`[data-window-key="imported-${index}"]`)!;
      await vi.waitFor(() => {
        for (const index of watched) expect(projectHeader(index)).toBeNull();
        expect(slot(69).offsetHeight).toBeLessThan(slot(70).offsetHeight);
      });
      const estimated = watched.map((index) => slot(index).getBoundingClientRect().height);
      expect(new Set(estimated).size).toBe(watched.length);
      const measured: number[] = [];
      for (const index of watched) {
        viewport.scrollTop +=
          slot(index).getBoundingClientRect().top - viewport.getBoundingClientRect().top;
        await vi.waitFor(() => expect(projectHeader(index)).toBeTruthy());
        await vi.waitFor(() =>
          expect(slot(index).getAnimations({ subtree: true })).toHaveLength(0),
        );
        measured.push(slot(index).getBoundingClientRect().height);
      }
      for (const [position, height] of measured.entries()) {
        expect(height, `project ${watched[position]}`).toBeCloseTo(estimated[position]!, 0);
      }
    } finally {
      await cleanup();
    }
  });

  it.each(["Activity", "Kanban"] as const)(
    "limits %s rendering and Git polling across a large scroll jump",
    async (surface) => {
      const activity = surface === "Activity";
      persistSidebarUiState({
        ...readSidebarUiState(),
        activityViewEnabled: activity,
        activityGroupMode: "project",
      });
      const extraCards = activity
        ? []
        : Array.from({ length: 24 }, (_, row) => importedThread(80, `card-${row}`));
      seedImportedProjects(160, extraCards);
      snapshot = {
        ...snapshot,
        threads: snapshot.threads.map((thread) => ({
          ...thread,
          latestTurn: {
            turnId: TurnId.makeUnsafe(`turn-${thread.id}`),
            state: "completed",
            requestedAt: NOW_ISO,
            startedAt: NOW_ISO,
            completedAt: NOW_ISO,
            assistantMessageId: null,
          },
        })),
      };
      const { cache, cleanup } = await mountApp(activity ? undefined : "/kanban");
      try {
        const slots = () => [
          ...document.querySelectorAll<HTMLElement>(
            `${activity ? "div" : "section"}[data-window-key^="imported-"]`,
          ),
        ];
        const content = activity ? '[data-testid^="activity-thread-"]' : "h2";
        await vi.waitFor(() => expect(slots().length).toBeGreaterThan(150), { timeout: 30_000 });
        const target = slots().find(
          (slot) => slot.dataset.windowKey === (activity ? "imported-80-0" : "imported-80"),
        )!;
        const viewport = activity
          ? target.closest<HTMLElement>('[data-slot="scroll-area-viewport"]')!
          : target.parentElement!;
        const span = () => (activity ? viewport.scrollHeight : viewport.scrollWidth);
        if (activity) {
          // The initial selection reveal scrolls the viewport on the next animation frame.
          await vi.waitFor(() => {
            const row = viewport.querySelector(`[data-testid="activity-thread-${THREAD_ID}"]`)!;
            const bounds = row.getBoundingClientRect();
            const frame = viewport.getBoundingClientRect();
            expect(bounds.top).toBeGreaterThanOrEqual(frame.top - 1);
            expect(bounds.bottom).toBeLessThanOrEqual(frame.bottom + 1);
          });
        }
        await vi.waitFor(() => {
          expect(target.querySelector(content)).toBeNull();
          expect(pollsCheckout(cache, 80)).toBe(false);
        });
        const total = span();
        const frame = viewport.getBoundingClientRect();
        const bounds = target.getBoundingClientRect();
        if (activity) viewport.scrollTop += bounds.top - frame.top;
        else viewport.scrollLeft += bounds.left - frame.left;
        await vi.waitFor(() => {
          expect(target.querySelector(content)).toBeTruthy();
          expect(pollsCheckout(cache, 80)).toBe(true);
        });
        expect(slots().filter((slot) => slot.querySelector(content)).length).toBeLessThan(
          activity ? 40 : 12,
        );
        expect(activeQueries(cache, "git", "status")).toBeLessThan(55);
        expect(span()).toBe(total);
        if (!activity) {
          const cards = target.querySelector("ul")!;
          cards.scrollTop = 60;
          expect(cards.scrollTop).toBe(60);
        }
        viewport.scrollTo(0, 0);
        await vi.waitFor(() => {
          expect(target.querySelector(content)).toBeNull();
          expect(pollsCheckout(cache, 80)).toBe(false);
        });
        if (!activity) {
          viewport.scrollLeft += target.getBoundingClientRect().left - frame.left;
          await vi.waitFor(() => expect(target.querySelector("ul")?.scrollTop).toBe(60));
        }
      } finally {
        await cleanup();
      }
    },
  );
});
