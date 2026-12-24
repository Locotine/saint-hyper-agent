// FILE: remoteThreadNavigation.ts
// Purpose: Lets the sidebar's thread shortcuts (jump by number, next/previous, next needing
//          attention) reach connected hosts' rows beside this computer's.
// Layer: Sidebar UI support
// Exports: RemoteThreadJumpLabels, remoteThreadRowAttributes, readVisibleRemoteThreadIds,
//          mergeSidebarThreadOrder, readHostAttentionCandidates, useOpenHostThread

import type { ThreadId } from "@saint/contracts";
import {
  LOCAL_HOST_ID,
  scopeThread,
  unscopeThread,
  type HostId,
  type ScopedThreadId,
} from "@saint/shared/hostId";
import { isSidechatThread } from "@saint/shared/sidechatThread";
import { useNavigate, useRouter } from "@tanstack/react-router";
import { createContext, useCallback } from "react";

import { hostStores } from "~/hosts/hostStores";
import { useSplitViewStore } from "~/splitViewStore";
import { resolveHostThreadSplit } from "~/threadActivation.logic";
import type { SidebarThreadSummary } from "~/types";
import { useOptionalSidebar } from "./ui/sidebar";

/** Shortcut hints by host-qualified thread id, while the jump modifier is held. */
export const RemoteThreadJumpLabels = createContext<ReadonlyMap<string, string>>(new Map());

/** The part of the sidebar a host's row is listed in. */
export type RemoteThreadSection = "pinned" | "project" | "snoozed";

export function remoteThreadRowAttributes(section: RemoteThreadSection, id: ScopedThreadId) {
  return { "data-remote-thread-section": section, "data-remote-thread-id": id };
}

/**
 * The hosts' rows on screen, in the order shown. Read when a key is pressed: each host group owns
 * its folds and paging, and what is mounted and laid out is exactly what the user can see.
 */
export function readVisibleRemoteThreadIds(section: RemoteThreadSection): ThreadId[] {
  return [
    ...document.querySelectorAll<HTMLElement>(`[data-remote-thread-section="${section}"]`),
  ].flatMap((row) =>
    row.dataset.remoteThreadId && row.getClientRects().length > 0
      ? [row.dataset.remoteThreadId as ThreadId]
      : [],
  );
}

/** One top-to-bottom order: each section lists this computer's rows, then the hosts'. */
export function mergeSidebarThreadOrder(input: {
  localIds: readonly ThreadId[];
  localPinnedIds: ReadonlySet<ThreadId>;
  localSnoozedIds: ReadonlySet<ThreadId>;
  remote: Readonly<Record<RemoteThreadSection, readonly ThreadId[]>>;
  /** The Activity view lists the hosts' chats below its Snoozed section. */
  snoozedBeforeRemoteProjects?: boolean;
}): ThreadId[] {
  const { localIds, localPinnedIds, localSnoozedIds, remote } = input;
  const pinned = localIds.filter((id) => localPinnedIds.has(id));
  const snoozed = localIds.filter((id) => !localPinnedIds.has(id) && localSnoozedIds.has(id));
  const listed = localIds.filter((id) => !localPinnedIds.has(id) && !localSnoozedIds.has(id));
  return [
    ...new Set([
      ...pinned,
      ...remote.pinned,
      ...listed,
      ...(input.snoozedBeforeRemoteProjects
        ? [...snoozed, ...remote.snoozed, ...remote.project]
        : [...remote.project, ...snoozed, ...remote.snoozed]),
    ]),
  ];
}

/** Connected hosts' listed chats, each under its host-qualified id. */
export function readHostAttentionCandidates(): SidebarThreadSummary[] {
  return hostStores
    .hostIds()
    .filter((hostId) => hostId !== LOCAL_HOST_ID && hostStores.status(hostId).status === "live")
    .flatMap((hostId) =>
      Object.values(hostStores.get(hostId).getState().sidebarThreadSummaryById)
        .filter(
          (thread) =>
            !thread.archivedAt &&
            thread.snoozedUntil == null &&
            !thread.parentThreadId &&
            !isSidechatThread(thread),
        )
        .map((thread) => ({
          ...thread,
          id: scopeThread(hostId, thread.id) as string as ThreadId,
        })),
    );
}

/** Opens a host's thread; one held by a split focuses its pane, like this computer's rows. */
export function useOpenHostThread(): (scopedId: ScopedThreadId) => void {
  const navigate = useNavigate();
  const router = useRouter();
  const sidebar = useOptionalSidebar();
  return useCallback(
    (scopedId) => {
      const { hostId, threadId }: { hostId: HostId; threadId: ThreadId } = unscopeThread(scopedId);
      const splitViews = useSplitViewStore.getState();
      const split = resolveHostThreadSplit({
        hostId,
        threadId,
        routeSplitViewId: router.state.location.search.splitViewId,
        splitViewsById: splitViews.splitViewsById,
      });
      if (split) splitViews.setFocusedPane(split.splitViewId, split.paneId);
      void navigate({
        to: "/$threadId",
        params: { threadId: scopedId },
        ...(split ? { search: () => ({ splitViewId: split.splitViewId }) } : {}),
      });
      if (sidebar?.isMobile) sidebar.setOpenMobile(false);
    },
    [navigate, router, sidebar],
  );
}
