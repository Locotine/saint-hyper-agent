// FILE: useRecentViewSwitcher.ts
// Purpose: Own the Ctrl+Tab recent-primary-view MRU wiring for the chat shell.
// Layer: UI hook
// Exports: useRecentViewSwitcher

import {
  LOCAL_HOST_ID,
  hostIdOf,
  localThreadIds,
  parseScopedThreadId,
  scopeLocalThread,
  scopeThread,
  threadRouteParam,
  unscopeThread,
  type ScopedThreadId,
} from "@saint/shared/hostId";
import { ThreadId } from "@saint/contracts";
import type { ResolvedTerminalVisualIdentity } from "@saint/shared/terminalThreads";
import { useNavigate, useParams, useSearch } from "@tanstack/react-router";
import { useEffect, useRef, useState, useSyncExternalStore } from "react";

import { useComposerDraftStore } from "../composerDraftStore";
import { hostStores, readRemoteHosts, type RemoteHostView } from "../hosts/hostStores";
import { usePinnedThreadsStore } from "../pinnedThreadsStore";
import {
  buildRecentViewDisplayEntries,
  deriveCurrentRecentView,
  isAwayRecentView,
  pruneRecentViews,
  recentViewKey,
  resolveRecentViewNavigationIndex,
  type RecentView,
  type RecentViewAvailability,
  type RecentViewDisplayEntry,
  type RecentViewThreadDraftSummary,
} from "../recentViews.logic";
import { resolveRecentThreadSplitActivation } from "../recentViewActivation.logic";
import { useRecentViewsStore } from "../recentViewsStore";
import { collectLeaves } from "../splitView.logic";
import { useSplitViewStore } from "../splitViewStore";
import { useStore } from "../store";
import { useThreadDetailPrewarm } from "../threadDetailPrewarm";
import { useThreadPrewarmIntent } from "../threadPrewarmIntent";
import { selectThreadTerminalState, useTerminalStateStore } from "../terminalStateStore";
import {
  resolveTerminalVisualIdentityMap,
  selectRepresentativeTerminalVisualIdentity,
} from "../terminalVisualIdentity";
import { useCommittedPathname } from "./useCommittedPathname";
import type { useHandleNewThread } from "./useHandleNewThread";
import { isSidechatThread } from "@saint/shared/sidechatThread";

type NewThreadContext = ReturnType<typeof useHandleNewThread>;

const EMPTY_RECENT_VIEW_ENTRIES: RecentViewDisplayEntry[] = [];
const NO_REMOTE_HOSTS: readonly RemoteHostView[] = [];
const readNoRemoteHosts = () => NO_REMOTE_HOSTS;

interface RecentViewSwitcherState {
  selectedIndex: number;
  selectedKey: string;
}

interface UseRecentViewSwitcherInput {
  activeContextThreadId: NewThreadContext["activeContextThreadId"];
  activeDraftThread: NewThreadContext["activeDraftThread"];
  projects: NewThreadContext["projects"];
}

// Encapsulates recent-view persistence, pruning, prewarm, and activation.
export function useRecentViewSwitcher(input: UseRecentViewSwitcherInput) {
  const navigate = useNavigate();
  const pathname = useCommittedPathname();
  const routeThreadId = useParams({
    strict: false,
    select: (params) => (params.threadId ? ThreadId.makeUnsafe(params.threadId) : null),
  });
  const routeSearch = useSearch({ strict: false }) as Record<string, unknown>;
  const [recentSwitcherState, setRecentSwitcherState] = useState<RecentViewSwitcherState | null>(
    null,
  );
  const recentViews = useRecentViewsStore((state) => state.recentViews);
  const recordRecentView = useRecentViewsStore((state) => state.recordRecentView);
  const pruneRecentViewsStore = useRecentViewsStore((state) => state.pruneRecentViews);
  const { prewarmThreadDetails } = useThreadDetailPrewarm();
  const threadPrewarm = useThreadPrewarmIntent();
  const persistedPinnedThreadIds = usePinnedThreadsStore((state) => state.pinnedThreadIds);
  const draftThreadsByThreadId = useComposerDraftStore((state) => state.draftThreadsByThreadId);
  const sidebarThreadSummaryById = useStore((state) => state.sidebarThreadSummaryById);
  const terminalStateByThreadId = useTerminalStateStore((state) => state.terminalStateByThreadId);
  const openChatThreadPage = useTerminalStateStore((state) => state.openChatThreadPage);
  const openTerminalThreadPage = useTerminalStateStore((state) => state.openTerminalThreadPage);
  const threadsHydrated = useStore((state) => state.threadsHydrated);
  const routeSplitViewId =
    typeof routeSearch.splitViewId === "string" ? routeSearch.splitViewId : undefined;
  const settingsSection = typeof routeSearch.section === "string" ? routeSearch.section : undefined;
  const currentRecentView = deriveCurrentRecentView({
    pathname,
    routeThreadId,
    activeThreadId: routeThreadId ? (input.activeContextThreadId ?? routeThreadId) : null,
    splitViewId: routeSplitViewId,
    settingsSection,
  });
  const currentRecentViewKey = currentRecentView ? recentViewKey(currentRecentView) : null;
  const recentThreadIds = localThreadIds(
    recentViews.flatMap((view) => (view.kind === "thread" ? [view.threadId] : [])),
  );
  const switcherOpen = recentSwitcherState !== null;
  // Followed only while the switcher shows, so a host's streaming does not re-render the shell.
  const remoteHosts = useSyncExternalStore(
    hostStores.subscribe,
    switcherOpen ? readRemoteHosts : readNoRemoteHosts,
    readNoRemoteHosts,
  );
  let recentViewEntries: RecentViewDisplayEntry[] = EMPTY_RECENT_VIEW_ENTRIES;
  if (switcherOpen) {
    const terminalVisualIdentityByThreadId = new Map<
      ScopedThreadId,
      ResolvedTerminalVisualIdentity
    >();
    for (const view of recentViews) {
      if (view.kind !== "thread") continue;
      const terminalState = selectThreadTerminalState(terminalStateByThreadId, view.threadId);
      if (terminalState.entryPoint === "terminal") {
        const terminalVisualIdentityById = resolveTerminalVisualIdentityMap({
          runningTerminalIds: terminalState.runningTerminalIds,
          terminalAttentionStatesById: terminalState.terminalAttentionStatesById,
          terminalCliKindsById: terminalState.terminalCliKindsById,
          terminalIds: terminalState.terminalIds,
          terminalLabelsById: terminalState.terminalLabelsById,
          terminalTitleOverridesById: terminalState.terminalTitleOverridesById,
        });
        const representativeIdentity = selectRepresentativeTerminalVisualIdentity({
          activeTerminalId: terminalState.activeTerminalId,
          terminalIds: terminalState.terminalIds,
          terminalVisualIdentityById,
        });
        if (representativeIdentity) {
          terminalVisualIdentityByThreadId.set(view.threadId, representativeIdentity.identity);
        }
      }
    }
    const draftThreadsById: Record<string, RecentViewThreadDraftSummary> = {};
    for (const [key, draftThread] of Object.entries(draftThreadsByThreadId)) {
      const scopedId = parseScopedThreadId(key);
      if (scopedId === null) continue;
      draftThreadsById[scopedId] = {
        id: unscopeThread(scopedId).threadId,
        projectId: draftThread.projectId,
      };
    }
    if (input.activeDraftThread && input.activeContextThreadId) {
      draftThreadsById[scopeLocalThread(input.activeContextThreadId)] = {
        id: input.activeContextThreadId,
        projectId: input.activeDraftThread.projectId,
      };
    }
    recentViewEntries = buildRecentViewDisplayEntries({
      recentViews: recentViews.filter(
        (view) => !isAwayRecentView(view, remoteHosts, currentRecentView),
      ),
      currentView: currentRecentView,
      threadsById: sidebarThreadSummaryById,
      draftThreadsById,
      projects: input.projects,
      remoteHosts,
      pinnedThreadIds: persistedPinnedThreadIds,
      terminalVisualIdentityByThreadId,
    });
  }
  const currentRecentViewRef = useRef<RecentView | null>(currentRecentView);
  const recentSwitcherStateRef = useRef<RecentViewSwitcherState | null>(recentSwitcherState);
  const recentViewsRef = useRef(recentViews);
  const activeContextThreadIdRef = useRef(input.activeContextThreadId);
  const activeDraftThreadRef = useRef(input.activeDraftThread);
  const didHydrationPruneRef = useRef(false);

  useEffect(() => {
    currentRecentViewRef.current = currentRecentView;
  }, [currentRecentView]);

  useEffect(() => {
    recentSwitcherStateRef.current = recentSwitcherState;
  }, [recentSwitcherState]);

  useEffect(() => {
    recentViewsRef.current = recentViews;
  }, [recentViews]);

  useEffect(() => {
    activeContextThreadIdRef.current = input.activeContextThreadId;
  }, [input.activeContextThreadId]);

  useEffect(() => {
    activeDraftThreadRef.current = input.activeDraftThread;
  }, [input.activeDraftThread]);

  const buildRecentViewAvailability = (): RecentViewAvailability => {
    const sidebarThreadSummaryById = useStore.getState().sidebarThreadSummaryById;
    const draftThreadsByThreadId = useComposerDraftStore.getState().draftThreadsByThreadId;
    const splitViewsById = useSplitViewStore.getState().splitViewsById;
    const activeContextThreadId = activeContextThreadIdRef.current;
    const activeDraftThread = activeDraftThreadRef.current;

    const availableThreadIds = new Set<ScopedThreadId>();
    for (const [threadId, thread] of Object.entries(sidebarThreadSummaryById)) {
      if (!thread || !isSidechatThread(thread)) {
        availableThreadIds.add(scopeLocalThread(ThreadId.makeUnsafe(threadId)));
      }
    }
    const remoteHosts = readRemoteHosts().filter((host) => host.live);
    for (const host of remoteHosts) {
      for (const [threadId, thread] of Object.entries(host.threadsById)) {
        if (!thread || !isSidechatThread(thread)) {
          availableThreadIds.add(scopeThread(host.hostId, ThreadId.makeUnsafe(threadId)));
        }
      }
    }
    // A host that is away (or not connected yet) cannot say which of its chats still exist, so
    // its views are kept until it can; `isAwayRecentView` keeps them out of sight.
    for (const view of recentViewsRef.current) {
      if (view.kind !== "thread") continue;
      const hostId = hostIdOf(view.threadId);
      if (hostId !== LOCAL_HOST_ID && !remoteHosts.some((host) => host.hostId === hostId)) {
        availableThreadIds.add(view.threadId);
      }
    }
    for (const key of Object.keys(draftThreadsByThreadId)) {
      availableThreadIds.add(key as ScopedThreadId);
    }
    if (activeDraftThread && activeContextThreadId) {
      availableThreadIds.add(scopeLocalThread(activeContextThreadId));
    }

    const availableSplitViewIds = new Set(
      Object.keys(splitViewsById).filter((splitViewId) => Boolean(splitViewsById[splitViewId])),
    );
    const threadIdsBySplitViewId = new Map<string, Set<ScopedThreadId>>();
    for (const [splitViewId, splitView] of Object.entries(splitViewsById)) {
      if (!splitView) continue;
      const threadIds = new Set<ScopedThreadId>();
      for (const leaf of collectLeaves(splitView.root)) {
        if (leaf.threadId) {
          threadIds.add(scopeThread(splitView.hostId, leaf.threadId));
        }
      }
      threadIdsBySplitViewId.set(splitViewId, threadIds);
    }

    return {
      availableThreadIds,
      availableSplitViewIds,
      threadIdsBySplitViewId,
    };
  };

  // What the switcher may open now. A chat on a host that is away is skipped, not forgotten.
  const readReachableRecentViews = (): RecentView[] => {
    const hosts = readRemoteHosts();
    return pruneRecentViews(recentViewsRef.current, buildRecentViewAvailability()).filter(
      (view) => !isAwayRecentView(view, hosts, currentRecentViewRef.current),
    );
  };

  useEffect(() => {
    if (!currentRecentView) return;
    recordRecentView(currentRecentView);
  }, [currentRecentView, currentRecentViewKey, recordRecentView]);

  useEffect(() => {
    prewarmThreadDetails(recentThreadIds);
  }, [prewarmThreadDetails, recentThreadIds]);

  useEffect(() => {
    if (!threadsHydrated || didHydrationPruneRef.current) return;
    didHydrationPruneRef.current = true;
    pruneRecentViewsStore(buildRecentViewAvailability());
  }, [buildRecentViewAvailability, pruneRecentViewsStore, threadsHydrated]);

  const activateRecentView = (view: RecentView) => {
    switch (view.kind) {
      case "thread": {
        const { hostId, threadId } = unscopeThread(view.threadId);
        threadPrewarm.prewarm(hostId, threadId);
        const splitActivation = resolveRecentThreadSplitActivation({
          view,
          splitViewsById: useSplitViewStore.getState().splitViewsById,
        });
        if (splitActivation) {
          useSplitViewStore
            .getState()
            .setFocusedPane(splitActivation.splitViewId, splitActivation.paneId);
        }
        const terminalState = selectThreadTerminalState(
          useTerminalStateStore.getState().terminalStateByThreadId,
          view.threadId,
        );
        if (terminalState.entryPoint === "terminal") {
          openTerminalThreadPage(view.threadId);
        } else {
          openChatThreadPage(view.threadId);
        }
        void navigate({
          to: "/$threadId",
          params: { threadId: threadRouteParam(hostId, threadId) },
          search: () => (splitActivation ? { splitViewId: splitActivation.splitViewId } : {}),
        });
        return;
      }
      case "settings":
        void navigate({
          to: "/settings",
          search: () => (view.section ? { section: view.section } : {}),
        });
        return;
      case "plugins":
        void navigate({ to: "/plugins" });
        return;
    }
  };

  const commitRecentSwitcherSelection = () => {
    const state = recentSwitcherStateRef.current;
    if (!state) return;
    const views = readReachableRecentViews();
    const view =
      views.find((candidate) => recentViewKey(candidate) === state.selectedKey) ??
      views[state.selectedIndex];
    setRecentSwitcherState(null);
    if (!view) return;
    activateRecentView(view);
  };

  const cancelRecentSwitcher = () => {
    setRecentSwitcherState(null);
  };

  const openOrAdvanceRecentSwitcher = (direction: "next" | "previous") => {
    const currentState = recentSwitcherStateRef.current;
    if (currentState === null) pruneRecentViewsStore(buildRecentViewAvailability());
    const views = readReachableRecentViews();
    const selectedIndex = resolveRecentViewNavigationIndex({
      recentViews: views,
      currentView: currentRecentViewRef.current,
      selectedKey: currentState?.selectedKey,
      direction,
    });

    if (selectedIndex === null) {
      return false;
    }

    const selectedView = views[selectedIndex];
    if (!selectedView) {
      return false;
    }

    if (selectedView.kind === "thread") {
      const { hostId, threadId } = unscopeThread(selectedView.threadId);
      threadPrewarm.prewarm(hostId, threadId);
    }

    setRecentSwitcherState({
      selectedIndex,
      selectedKey: recentViewKey(selectedView),
    });
    return true;
  };

  useEffect(() => {
    const onWindowKeyUp = (event: KeyboardEvent) => {
      if (!recentSwitcherStateRef.current || event.ctrlKey) {
        return;
      }
      event.preventDefault();
      event.stopPropagation();
      commitRecentSwitcherSelection();
    };
    const onWindowBlur = () => {
      commitRecentSwitcherSelection();
    };

    window.addEventListener("keyup", onWindowKeyUp, { capture: true });
    window.addEventListener("blur", onWindowBlur);
    return () => {
      window.removeEventListener("keyup", onWindowKeyUp, { capture: true });
      window.removeEventListener("blur", onWindowBlur);
    };
  }, [commitRecentSwitcherSelection]);

  // The list can shrink while it is open (a host drops): keep the highlight on its own row.
  const selectedEntryIndex = recentViewEntries.findIndex(
    (entry) => entry.key === recentSwitcherState?.selectedKey,
  );
  return {
    recentSwitcherState:
      recentSwitcherState && selectedEntryIndex >= 0
        ? { ...recentSwitcherState, selectedIndex: selectedEntryIndex }
        : recentSwitcherState,
    recentViewEntries,
    openOrAdvanceRecentSwitcher,
    commitRecentSwitcherSelection,
    cancelRecentSwitcher,
  };
}
