// FILE: recentViews.logic.ts
// Purpose: Pure helpers for the Ctrl+Tab recent primary-view switcher.
// Layer: UI state logic
// Exports: recent view types plus MRU update, pruning, and display derivation helpers

import type { ProjectId, ProviderKind, ThreadId } from "@saint/contracts";
import {
  LOCAL_HOST_ID,
  hostIdOf,
  scopeLocalThread,
  unscopeThread,
  type ScopedThreadId,
} from "@saint/shared/hostId";
import type {
  ResolvedTerminalVisualIdentity,
  TerminalIconKey,
} from "@saint/shared/terminalThreads";
import type { RemoteHostView } from "./hosts/hostStores";
import type { Project, SidebarThreadSummary } from "./types";

export const MAX_RECENT_VIEWS = 5;

export type RecentView =
  | {
      kind: "thread";
      threadId: ScopedThreadId;
      splitViewId?: string | undefined;
    }
  | {
      kind: "settings";
      section?: string | undefined;
    }
  | {
      kind: "plugins";
    };

export interface RecentViewDisplayEntry {
  key: string;
  view: RecentView;
  kind: RecentView["kind"];
  icon: RecentViewDisplayIcon;
  title: string;
  subtitle: string;
  isCurrent: boolean;
  isPinned: boolean;
  isSplit: boolean;
  isTerminal: boolean;
  provider?: ProviderKind | undefined;
  terminalVisualIdentity?: ResolvedTerminalVisualIdentity | undefined;
}

export type RecentViewDisplayIcon =
  | { kind: "chat" }
  | { kind: "provider"; provider: ProviderKind }
  | { kind: "terminal"; iconKey: TerminalIconKey }
  | { kind: "settings" }
  | { kind: "plugins" };

export interface RecentViewThreadDraftSummary {
  id: ThreadId;
  projectId: ProjectId;
  title?: string | undefined;
  isPinned?: boolean | undefined;
}

export interface RecentViewAvailability {
  availableThreadIds: ReadonlySet<ScopedThreadId>;
  availableSplitViewIds: ReadonlySet<string>;
  threadIdsBySplitViewId?: ReadonlyMap<string, ReadonlySet<ScopedThreadId>> | undefined;
}

const SETTINGS_LABELS: Readonly<Record<string, string>> = {
  general: "General",
  appearance: "Appearance",
  providers: "Providers",
  integrations: "Integrations",
  keybindings: "Keybindings",
};

function normalizeOptionalId(value: string | null | undefined): string | undefined {
  const trimmed = value?.trim() ?? "";
  return trimmed.length > 0 ? trimmed : undefined;
}

export function recentViewKey(view: RecentView): string {
  switch (view.kind) {
    case "thread":
      return view.splitViewId
        ? `thread:${view.threadId}:split:${view.splitViewId}`
        : `thread:${view.threadId}`;
    case "settings":
      return view.section ? `settings:${view.section}` : "settings";
    case "plugins":
      return "plugins";
  }
}

export function deriveCurrentRecentView(input: {
  pathname: string;
  routeThreadId: ThreadId | null;
  activeThreadId: ThreadId | null;
  splitViewId?: string | undefined;
  settingsSection?: string | undefined;
}): RecentView | null {
  const splitViewId = normalizeOptionalId(input.splitViewId);

  if (input.pathname === "/settings") {
    const section = normalizeOptionalId(input.settingsSection);
    return {
      kind: "settings",
      ...(section ? { section } : {}),
    };
  }

  if (input.pathname === "/plugins") {
    return { kind: "plugins" };
  }

  if (input.routeThreadId) {
    return {
      kind: "thread",
      threadId: scopeLocalThread(input.activeThreadId ?? input.routeThreadId),
      ...(splitViewId ? { splitViewId } : {}),
    };
  }

  return null;
}

export function upsertRecentView(
  recentViews: readonly RecentView[],
  view: RecentView,
  limit = MAX_RECENT_VIEWS,
): RecentView[] {
  const key = recentViewKey(view);
  const deduped = recentViews.filter((entry) => recentViewKey(entry) !== key);
  return [view, ...deduped].slice(0, limit);
}

export function pruneRecentViews(
  recentViews: readonly RecentView[],
  availability: RecentViewAvailability,
  limit = MAX_RECENT_VIEWS,
): RecentView[] {
  const nextViews: RecentView[] = [];
  const seenKeys = new Set<string>();

  for (const view of recentViews) {
    const normalized = normalizeAvailableView(view, availability);
    if (!normalized) continue;

    const key = recentViewKey(normalized);
    if (seenKeys.has(key)) continue;
    seenKeys.add(key);
    nextViews.push(normalized);

    if (nextViews.length >= limit) break;
  }

  return nextViews;
}

/**
 * True for a chat on a host that is out of reach. Such a view is left out of the switcher, where
 * it could open nothing, but stays remembered for when the host is back. The chat being viewed
 * still counts: its last known content is on screen.
 */
export function isAwayRecentView(
  view: RecentView,
  remoteHosts: readonly RemoteHostView[],
  currentView: RecentView | null,
): boolean {
  if (view.kind !== "thread") return false;
  const hostId = hostIdOf(view.threadId);
  if (hostId === LOCAL_HOST_ID) return false;
  if (currentView?.kind === "thread" && currentView.threadId === view.threadId) return false;
  return !remoteHosts.some((host) => host.hostId === hostId && host.live);
}

function normalizeAvailableView(
  view: RecentView,
  availability: RecentViewAvailability,
): RecentView | null {
  switch (view.kind) {
    case "thread": {
      if (!availability.availableThreadIds.has(view.threadId)) {
        return null;
      }
      if (view.splitViewId) {
        const splitThreadIds = availability.threadIdsBySplitViewId?.get(view.splitViewId);
        const splitStillContainsThread = splitThreadIds ? splitThreadIds.has(view.threadId) : true;
        if (
          !availability.availableSplitViewIds.has(view.splitViewId) ||
          !splitStillContainsThread
        ) {
          return { kind: "thread", threadId: view.threadId };
        }
      }
      return view;
    }
    case "settings":
    case "plugins":
      return view;
  }
}

function resolveThreadDisplayIcon(input: {
  provider?: ProviderKind | undefined;
  terminalVisualIdentity?: ResolvedTerminalVisualIdentity | null | undefined;
}): RecentViewDisplayIcon {
  if (input.terminalVisualIdentity) {
    return { kind: "terminal", iconKey: input.terminalVisualIdentity.iconKey };
  }
  if (input.provider) {
    return { kind: "provider", provider: input.provider };
  }
  return { kind: "chat" };
}

export function resolveRecentViewNavigationIndex(input: {
  recentViews: readonly RecentView[];
  currentView: RecentView | null;
  selectedKey?: string | null | undefined;
  direction: "next" | "previous";
}): number | null {
  const { recentViews, currentView, selectedKey, direction } = input;
  if (recentViews.length < 2) {
    return null;
  }

  const delta = direction === "next" ? 1 : -1;
  const preferredKey = selectedKey ?? (currentView ? recentViewKey(currentView) : null);
  const preferredIndex =
    preferredKey === null
      ? -1
      : recentViews.findIndex((view) => recentViewKey(view) === preferredKey);
  const startIndex = preferredIndex >= 0 ? preferredIndex : 0;
  return (startIndex + delta + recentViews.length) % recentViews.length;
}

export function buildRecentViewDisplayEntries(input: {
  recentViews: readonly RecentView[];
  currentView: RecentView | null;
  threadsById: Readonly<Record<string, SidebarThreadSummary | undefined>>;
  /** Drafts of every host, by scoped id. */
  draftThreadsById?: Readonly<Record<string, RecentViewThreadDraftSummary | undefined>>;
  projects: readonly Project[];
  /** The other hosts' chats and projects; `threadsById` and `projects` are this computer's. */
  remoteHosts?: readonly RemoteHostView[];
  pinnedThreadIds: readonly ScopedThreadId[];
  terminalVisualIdentityByThreadId?: ReadonlyMap<ScopedThreadId, ResolvedTerminalVisualIdentity>;
}): RecentViewDisplayEntry[] {
  const currentKey = input.currentView ? recentViewKey(input.currentView) : null;
  const pinnedThreadIds = new Set(input.pinnedThreadIds);

  return input.recentViews.map((view) => {
    const key = recentViewKey(view);
    const terminalVisualIdentity =
      view.kind === "thread" ? input.terminalVisualIdentityByThreadId?.get(view.threadId) : null;
    const base = {
      key,
      view,
      kind: view.kind,
      isCurrent: key === currentKey,
      isPinned: false,
      isSplit: view.kind === "thread" && Boolean(view.splitViewId),
      isTerminal: Boolean(terminalVisualIdentity),
      ...(terminalVisualIdentity ? { terminalVisualIdentity } : {}),
    };

    switch (view.kind) {
      case "thread": {
        const { hostId, threadId } = unscopeThread(view.threadId);
        // Raw ids repeat across hosts: look the chat and its project up on its own host only.
        const host =
          hostId === LOCAL_HOST_ID
            ? input
            : input.remoteHosts?.find((candidate) => candidate.hostId === hostId);
        const summary = host?.threadsById[threadId];
        const thread = summary ?? input.draftThreadsById?.[view.threadId];
        const projectName = thread
          ? host?.projects.find((project) => project.id === thread.projectId)?.name
          : null;
        const provider = summary?.modelSelection.provider;
        const title = normalizeOptionalId(thread?.title) ?? "New chat";
        const subtitleParts = [
          projectName ?? "Chat",
          base.isTerminal ? "Terminal" : "Chat",
          base.isSplit ? "Split" : null,
        ].filter((part): part is string => Boolean(part));
        return {
          ...base,
          icon: resolveThreadDisplayIcon({ provider, terminalVisualIdentity }),
          provider,
          title,
          subtitle: subtitleParts.join(" · "),
          isPinned: pinnedThreadIds.has(view.threadId) || Boolean(thread?.isPinned),
        };
      }
      case "settings":
        return {
          ...base,
          icon: { kind: "settings" },
          title: "Settings",
          subtitle: view.section ? (SETTINGS_LABELS[view.section] ?? view.section) : "App settings",
        };
      case "plugins":
        return {
          ...base,
          icon: { kind: "plugins" },
          title: "Plugins",
          subtitle: "Extensions and integrations",
        };
    }
  });
}
