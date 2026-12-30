// FILE: recentViews.logic.test.ts
// Purpose: Verifies Ctrl+Tab recent-view MRU behavior without rendering React.
// Layer: UI state logic test

import { describe, expect, it } from "vitest";
import { ProjectId, ThreadId } from "@saint/contracts";
import {
  scopeLocalThread,
  scopeThread,
  type HostId,
  type ScopedThreadId,
} from "@saint/shared/hostId";
import type { ResolvedTerminalVisualIdentity } from "@saint/shared/terminalThreads";
import {
  buildRecentViewDisplayEntries,
  deriveCurrentRecentView,
  isAwayRecentView,
  pruneRecentViews,
  recentViewKey,
  resolveRecentViewNavigationIndex,
  upsertRecentView,
  type RecentView,
} from "./recentViews.logic";
import type { Project, SidebarThreadSummary } from "./types";

function threadId(value: string): ThreadId {
  return ThreadId.makeUnsafe(value);
}

function scoped(value: string): ScopedThreadId {
  return scopeLocalThread(threadId(value));
}

function projectId(value: string): ProjectId {
  return ProjectId.makeUnsafe(value);
}

describe("recent view MRU logic", () => {
  it("moves reopened views to the front and caps the list at five", () => {
    const recentViews = ["thread-1", "thread-2", "thread-3", "thread-4", "thread-5"].map((id) => ({
      kind: "thread" as const,
      threadId: scoped(id),
    }));

    const reopened = upsertRecentView(recentViews, {
      kind: "thread",
      threadId: scoped("thread-3"),
    });
    expect(reopened.map(recentViewKey)).toEqual([
      "thread:local~thread-3",
      "thread:local~thread-1",
      "thread:local~thread-2",
      "thread:local~thread-4",
      "thread:local~thread-5",
    ]);

    const withSixth = upsertRecentView(reopened, { kind: "settings" });
    expect(withSixth.map(recentViewKey)).toEqual([
      "settings",
      "thread:local~thread-3",
      "thread:local~thread-1",
      "thread:local~thread-2",
      "thread:local~thread-4",
    ]);
  });

  it("prunes deleted views and downgrades missing split views to plain threads", () => {
    const recentViews: RecentView[] = [
      { kind: "thread", threadId: scoped("thread-1"), splitViewId: "split-missing" },
      { kind: "thread", threadId: scoped("thread-deleted") },
      { kind: "plugins" },
    ];

    const pruned = pruneRecentViews(recentViews, {
      availableThreadIds: new Set([scoped("thread-1")]),
      availableSplitViewIds: new Set(["split-1"]),
    });

    expect(pruned).toEqual([{ kind: "thread", threadId: scoped("thread-1") }, { kind: "plugins" }]);
  });

  it("downgrades split views that no longer contain the saved thread", () => {
    const pruned = pruneRecentViews(
      [{ kind: "thread", threadId: scoped("thread-1"), splitViewId: "split-1" }],
      {
        availableThreadIds: new Set([scoped("thread-1"), scoped("thread-2")]),
        availableSplitViewIds: new Set(["split-1"]),
        threadIdsBySplitViewId: new Map([["split-1", new Set([scoped("thread-2")])]]),
      },
    );

    expect(pruned).toEqual([{ kind: "thread", threadId: scoped("thread-1") }]);
  });

  it("selects the previous MRU entry on the first forward cycle", () => {
    const recentViews: RecentView[] = [
      { kind: "thread", threadId: scoped("thread-current") },
      { kind: "settings" },
      { kind: "plugins" },
    ];

    expect(
      resolveRecentViewNavigationIndex({
        recentViews,
        currentView: recentViews[0] ?? null,
        direction: "next",
      }),
    ).toBe(1);
    expect(
      resolveRecentViewNavigationIndex({
        recentViews,
        currentView: recentViews[0] ?? null,
        selectedKey: recentViewKey(recentViews[1] as RecentView),
        direction: "previous",
      }),
    ).toBe(0);
  });

  it("derives only primary route views", () => {
    expect(
      deriveCurrentRecentView({
        pathname: "/thread-1",
        routeThreadId: threadId("thread-1"),
        activeThreadId: threadId("thread-focused"),
        splitViewId: "split-1",
      }),
    ).toEqual({
      kind: "thread",
      threadId: scoped("thread-focused"),
      splitViewId: "split-1",
    });

    expect(
      deriveCurrentRecentView({
        pathname: "/",
        routeThreadId: null,
        activeThreadId: null,
      }),
    ).toBeNull();
  });

  it("prefers terminal visual identity over thread provider for display icons", () => {
    const terminalThreadId = threadId("thread-terminal");
    const project = { id: projectId("project-1"), name: "Saint" } as Project;
    const threadSummary = {
      id: terminalThreadId,
      projectId: project.id,
      title: "Dev server",
      modelSelection: { provider: "codex", model: "gpt-5" },
    } as SidebarThreadSummary;

    const entries = buildRecentViewDisplayEntries({
      recentViews: [{ kind: "thread", threadId: scopeLocalThread(terminalThreadId) }],
      currentView: null,
      threadsById: { [terminalThreadId]: threadSummary },
      projects: [project],
      pinnedThreadIds: [],
      terminalVisualIdentityByThreadId: new Map<ScopedThreadId, ResolvedTerminalVisualIdentity>([
        [
          scopeLocalThread(terminalThreadId),
          {
            cliKind: null,
            iconKey: "terminal",
            state: "running",
            title: "bun dev",
          },
        ],
      ]),
    });

    expect(entries[0]).toMatchObject({
      icon: { kind: "terminal", iconKey: "terminal" },
      isTerminal: true,
      provider: "codex",
      subtitle: "Saint · Terminal",
      terminalVisualIdentity: {
        cliKind: null,
        iconKey: "terminal",
        state: "running",
        title: "bun dev",
      },
    });
  });

  it("titles a host's chat like a local one and keeps equal raw ids on two hosts apart", () => {
    const host = "ssh:0a1b2c3d" as HostId;
    const id = threadId("thread-1");
    const summary = (title: string) =>
      ({
        id,
        projectId: projectId("project-1"),
        title,
        modelSelection: { provider: "codex", model: "gpt-5" },
      }) as SidebarThreadSummary;
    const project = (name: string) => ({ id: projectId("project-1"), name }) as Project;

    const entries = buildRecentViewDisplayEntries({
      recentViews: [
        { kind: "thread", threadId: scopeThread(host, id) },
        { kind: "thread", threadId: scopeLocalThread(id) },
      ],
      currentView: null,
      threadsById: { [id]: summary("Local chat") },
      projects: [project("Local project")],
      remoteHosts: [
        {
          hostId: host,
          live: true,
          threadsById: { [id]: summary("Host chat") },
          projects: [project("Host project")],
        },
      ],
      pinnedThreadIds: [scopeThread(host, id)],
    });

    expect(
      entries.map(({ title, subtitle, provider, isPinned }) => ({
        title,
        subtitle,
        provider,
        isPinned,
      })),
    ).toEqual([
      { title: "Host chat", subtitle: "Host project · Chat", provider: "codex", isPinned: true },
      { title: "Local chat", subtitle: "Local project · Chat", provider: "codex", isPinned: false },
    ]);
  });

  it("treats a chat on an unreachable host as away unless it is the one being viewed", () => {
    const host = "ssh:0a1b2c3d" as HostId;
    const view: RecentView = { kind: "thread", threadId: scopeThread(host, threadId("t")) };
    const entry = (live: boolean) => [{ hostId: host, live, threadsById: {}, projects: [] }];

    expect(isAwayRecentView(view, entry(true), null)).toBe(false);
    expect(isAwayRecentView(view, entry(false), null)).toBe(true);
    expect(isAwayRecentView(view, [], null)).toBe(true);
    expect(isAwayRecentView(view, entry(false), view)).toBe(false);
    expect(isAwayRecentView({ kind: "thread", threadId: scoped("t") }, [], null)).toBe(false);
  });
});
