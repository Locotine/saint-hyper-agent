// FILE: OpenThreadTabStrip.tsx
// Purpose: Browser-style tabs for the open threads, shown in the chat header in place of
//          the thread title. Owns what is specific to threads: which tabs exist, the close
//          queue, the optimistic selection, renaming the active thread, and the tab's
//          context menu (the sidebar's thread menu plus the tab's own close actions).
// Layer: Chat header UI
// Depends on: open-thread tab hooks/store, the shared SurfaceContentTabs, and the sidebar's
//             thread context menu.

import type { ProjectId, ResolvedKeybindingsConfig, ThreadId } from "@saint/contracts";
import { LOCAL_HOST_ID, scopeThread } from "@saint/shared/hostId";
import { useEffect, useState, type RefObject } from "react";

import { useComposerDraftStore } from "~/composerDraftStore";
import { useHandleNewThread } from "~/hooks/useHandleNewThread";
import {
  useActivateThreadTab,
  useOpenThreadTabs,
  useReadRouteThreadId,
  useRecordOpenThreadTab,
} from "~/hooks/useOpenThreadTabs";
import { useOptimisticTabSelection } from "~/hooks/useOptimisticTabSelection";
import { useStableCallback } from "~/hooks/useStableCallback";
import { useRemoteHostAlias } from "~/hooks/useRemoteSshState";
import { useHostId } from "~/hosts/hostScope";
import { hostStores } from "~/hosts/hostStores";
import { resolveShortcutCommand } from "~/keybindings";
import { PlusSignIcon, TerminalIcon } from "~/lib/icons";
import { isTerminalFocused } from "~/lib/terminalFocus";
import { showThreadContextMenu } from "~/lib/threadContextMenu";
import { readLocalNativeApi } from "~/nativeApi";
import {
  closeOpenThreadTab,
  closeOpenThreadTabs,
  createOpenThreadTabCloseQueue,
  hostOpenThreadIds,
  type OpenThreadTab,
  type OpenThreadTabCloseScope,
  replaceLastTabWithFreshChat,
  resolveOpenThreadTabsInCloseScope,
} from "~/openThreadTabs.logic";
import { useOpenThreadTabsStore } from "~/openThreadTabsStore";
import { useThreadPrewarmIntent } from "~/threadPrewarmIntent";

import { ProviderIcon } from "../ProviderIcon";
import { getNextVisibleSidebarThreadId } from "../Sidebar.logic";
import { ThreadRunningSpinner } from "../ThreadRunningSpinner";
import { Button } from "../ui/button";
import { toastManager } from "../ui/toast";
import { Tooltip, TooltipPopup, TooltipTrigger } from "../ui/tooltip";
import { useRemoteThreadMenu } from "../useRemoteThreadMenu";
import { DOCK_HEADER_ICON_BUTTON_CLASS } from "./chatHeaderControls";
import { SurfaceContentTabs } from "./SurfaceContentTabs";

const CLOSE_TABS_MENU_ID_PREFIX = "close-tabs:";
const CLOSE_TABS_MENU_ROWS: readonly { scope: OpenThreadTabCloseScope; label: string }[] = [
  { scope: "left", label: "Close Tabs to the Left" },
  { scope: "right", label: "Close Tabs to the Right" },
  { scope: "others", label: "Close Other Tabs" },
];

export function OpenThreadTabStrip(props: {
  activeThreadId: ThreadId;
  keybindings: ResolvedKeybindingsConfig;
  closeActiveTabRef?: RefObject<(() => boolean) | null>;
  onRenameActiveThread: () => void;
  /**
   * Creates a thread in the active workspace, rendered as the strip's trailing `+` right
   * after the last tab. Null hides it: a thread with no project has no workspace to inherit.
   */
  onNewThread: (() => void) | null;
}) {
  const { activeThreadId, keybindings } = props;
  const hostId = useHostId();
  const remoteMenu = useRemoteThreadMenu({
    hostId,
    host: useRemoteHostAlias(hostId) ?? "the host",
  });
  useRecordOpenThreadTab(activeThreadId);
  const tabs = useOpenThreadTabs({ activeThreadId });
  const closeThreadTab = useOpenThreadTabsStore((state) => state.closeThreadTab);
  const pruneThreadTabs = useOpenThreadTabsStore((state) => state.pruneThreadTabs);
  const moveThreadTab = useOpenThreadTabsStore((state) => state.moveThreadTab);
  const activateThreadTab = useActivateThreadTab();
  const threadPrewarm = useThreadPrewarmIntent();
  const { handleNewThread, projects } = useHandleNewThread();
  const readRouteThreadId = useReadRouteThreadId();
  const [enqueueClose] = useState(createOpenThreadTabCloseQueue);
  // The clicked tab paints as active at once, like a selected sidebar row; the
  // thread itself (a whole chat to render) follows once that frame is on screen.
  const {
    shownKey: shownThreadId,
    select: selectTab,
    cancel: cancelTabSelection,
  } = useOptimisticTabSelection({
    activeKey: activeThreadId,
    hasTab: (threadId) => tabs.some((tab) => tab.threadId === threadId),
    activate: activateThreadTab,
  });

  // Previous/next tab, wrapping at either end like a browser. Steps from the tab painted
  // as active, so a quick run of presses walks the strip before each thread renders.
  const onKeyDown = useStableCallback((event: KeyboardEvent) => {
    if (event.defaultPrevented || event.repeat) return;
    const command = resolveShortcutCommand(event, keybindings, {
      context: { terminalFocus: isTerminalFocused() },
    });
    if (command !== "threadTab.next" && command !== "threadTab.previous") return;
    event.preventDefault();
    event.stopPropagation();
    const nextThreadId = getNextVisibleSidebarThreadId({
      visibleThreadIds: tabs.map((tab) => tab.threadId),
      activeThreadId: shownThreadId,
      direction: command === "threadTab.previous" ? "backward" : "forward",
    });
    if (nextThreadId && nextThreadId !== shownThreadId) selectTab(nextThreadId);
  });
  useEffect(() => {
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [onKeyDown]);

  const closeTab = (
    threadId: ThreadId,
    projectId: ProjectId,
    options?: { readonly removed?: boolean },
  ) => {
    cancelTabSelection();
    // A host's new chat is created on the host at once, not kept as a draft here: closing one
    // nobody wrote in would only swap it for another empty thread, so that last tab stays.
    const isUntouchedHostThread =
      hostId !== LOCAL_HOST_ID &&
      options?.removed !== true &&
      hostStores.peek(hostId)?.getState().sidebarThreadSummaryById[threadId]?.latestTurn === null;
    void enqueueClose(() => {
      const openThreadIds = hostOpenThreadIds(useOpenThreadTabsStore.getState().threadIds, hostId);
      return closeOpenThreadTab({
        // The tabs as clicked, minus any an earlier queued close has since dropped.
        tabs: tabs.filter((tab) => openThreadIds.includes(tab.threadId)),
        closedThreadId: threadId,
        activeThreadId: readRouteThreadId(),
        closeTab: (closedThreadId) => closeThreadTab(scopeThread(hostId, closedThreadId)),
        openTab: activateThreadTab,
        replaceLastTab: isUntouchedHostThread
          ? undefined
          : replaceLastTabWithFreshChat(() => {
              const project = projects.find((candidate) => candidate.id === projectId);
              // An unsent draft hidden from the strip is still open: go back to it with its
              // text instead of minting a fresh chat that would discard it.
              const openDraft = useComposerDraftStore
                .getState()
                .getDraftThreadByProjectId(projectId, "chat");
              const reuseOpenDraft =
                openDraft !== null &&
                useOpenThreadTabsStore.getState().threadIds.includes(openDraft.threadId);
              return handleNewThread(projectId, {
                fresh: !reuseOpenDraft,
                // Home and Hubs use their container workspace; ordinary projects keep
                // their chosen local/worktree default through handleNewThread.
                ...(project && project.kind !== "project"
                  ? { envMode: "local" as const, branch: null, worktreePath: null }
                  : {}),
              });
            }),
        readRouteThreadId,
      });
    }).then((result) => {
      if (!result.ok) {
        toastManager.add({
          type: "error",
          title: "Unable to close the tab",
          description: result.error,
        });
      }
    });
  };

  // Cmd/Ctrl+W lands here through useChatKeyboardShortcuts: close the tab the user is
  // looking at (the optimistically-painted one), exactly like its close button. A false
  // return tells the caller to leave the chord untouched (e.g. no matching tab).
  const closeActiveTab = useStableCallback(() => {
    const tab = tabs.find((candidate) => candidate.threadId === shownThreadId);
    if (!tab) return false;
    closeTab(tab.threadId, tab.projectId);
    return true;
  });
  useEffect(() => {
    const ref = props.closeActiveTabRef;
    if (!ref) return;
    ref.current = closeActiveTab;
    return () => {
      if (ref.current === closeActiveTab) ref.current = null;
    };
  }, [props.closeActiveTabRef, closeActiveTab]);

  const closeTabsInScope = (anchorThreadId: ThreadId, scope: OpenThreadTabCloseScope) => {
    cancelTabSelection();
    void enqueueClose(() => {
      const openThreadIds = hostOpenThreadIds(useOpenThreadTabsStore.getState().threadIds, hostId);
      return closeOpenThreadTabs({
        closedThreadIds: resolveOpenThreadTabsInCloseScope(
          // The tabs as right-clicked, minus any an earlier queued close has since dropped.
          tabs.filter((tab) => openThreadIds.includes(tab.threadId)),
          anchorThreadId,
          scope,
        ),
        keptThreadId: anchorThreadId,
        activeThreadId: readRouteThreadId(),
        closeTabs: (threadIds) => {
          const closed = new Set(threadIds.map((threadId) => scopeThread(hostId, threadId)));
          pruneThreadTabs((threadId) => !closed.has(threadId));
        },
        openTab: activateThreadTab,
        readRouteThreadId,
      });
    });
  };

  const openTabContextMenu = (tab: OpenThreadTab, position: { x: number; y: number }) => {
    // Plain rows in a group of their own, like a browser's tab menu. Only the scopes that
    // have tabs in them are listed: none on a lone tab, and no left (or right) row on the
    // first (or last) tab.
    const closeItems = CLOSE_TABS_MENU_ROWS.filter(
      (row) => resolveOpenThreadTabsInCloseScope(tabs, tab.threadId, row.scope).length > 0,
    ).map((row, index) => ({
      id: `${CLOSE_TABS_MENU_ID_PREFIX}${row.scope}`,
      label: row.label,
      separatorBefore: index === 0,
    }));
    const onCloseAction = (itemId: string) => {
      const row = CLOSE_TABS_MENU_ROWS.find(
        (candidate) => itemId === `${CLOSE_TABS_MENU_ID_PREFIX}${candidate.scope}`,
      );
      if (row) closeTabsInScope(tab.threadId, row.scope);
    };
    const menuOptions = { extraItems: closeItems, onExtraAction: onCloseAction };
    if (hostId !== LOCAL_HOST_ID) {
      // The sidebar's menu for a host's thread, whether or not its sidebar row is mounted.
      void remoteMenu.openMenu(tab.threadId, position, {
        ...menuOptions,
        onRemoved: () => closeTab(tab.threadId, tab.projectId, { removed: true }),
      });
      return;
    }
    if (showThreadContextMenu(tab.threadId, position, menuOptions)) return;
    const api = readLocalNativeApi();
    if (!api || closeItems.length === 0) return;
    void api.contextMenu.show(closeItems, position).then((itemId) => {
      if (itemId) onCloseAction(itemId);
    });
  };

  return (
    <>
      {remoteMenu.dialogs}
      <SurfaceContentTabs
        ariaLabel="Open threads"
        activeKey={shownThreadId}
        selectionAria="current"
        onMove={(threadId, overThreadId) =>
          moveThreadTab(scopeThread(hostId, threadId), scopeThread(hostId, overThreadId))
        }
        tabs={tabs.map((tab) => {
          const active = tab.threadId === shownThreadId;
          return {
            key: tab.threadId,
            title: tab.title,
            icon:
              // A running thread spins in place of its glyph, like its sidebar row.
              tab.isRunning ? (
                <span role="img" aria-label="Working" className="inline-flex">
                  <ThreadRunningSpinner className="size-3.5" />
                </span>
              ) : tab.isTerminal ? (
                <TerminalIcon className="size-3.5 text-[var(--color-text-accent)]" />
              ) : (
                <ProviderIcon provider={tab.provider} className="size-3.5" />
              ),
            onSelect: () => {
              if (!active) selectTab(tab.threadId);
            },
            onClose: () => closeTab(tab.threadId, tab.projectId),
            onTitleDoubleClick:
              tab.threadId === activeThreadId ? props.onRenameActiveThread : undefined,
            onContextMenu: (position) => openTabContextMenu(tab, position),
            onHoverChange: (event) => {
              if (event && !active) threadPrewarm.onPointerEnter(event, hostId, tab.threadId);
              else threadPrewarm.onPointerLeave();
            },
          };
        })}
        trailing={
          props.onNewThread ? (
            <Tooltip>
              <TooltipTrigger
                render={
                  <Button
                    type="button"
                    variant="chrome"
                    size="icon-xs"
                    aria-label="New thread in this workspace"
                    className={DOCK_HEADER_ICON_BUTTON_CLASS}
                    onClick={() => props.onNewThread?.()}
                  />
                }
              >
                <PlusSignIcon className="size-3.5" />
              </TooltipTrigger>
              <TooltipPopup side="bottom">New thread in this workspace</TooltipPopup>
            </Tooltip>
          ) : null
        }
      />
    </>
  );
}
