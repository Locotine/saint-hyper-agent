// FILE: useRemoveHostThreads.ts
// Purpose: Archives or deletes several threads of a connected host with the same follow-up as
//          this computer's bulk actions: worktrees are released, pins, drafts, terminals and
//          splits are dropped, and an open thread that went away is left.
// Layer: Web hook
// Exports: useRemoveHostThreads, dropHostThreadClientState

import type { GitRemoveWorktreeInput, ProjectId, ThreadId } from "@saint/contracts";
import { scopeThread, threadRouteParam, type HostId } from "@saint/shared/hostId";
import { isSidechatThread } from "@saint/shared/sidechatThread";
import { useQueryClient } from "@tanstack/react-query";
import { useNavigate, useRouter } from "@tanstack/react-router";

import { useAppSettings } from "~/appSettings";
import { getFallbackThreadIdAfterDelete } from "~/components/Sidebar.logic";
import { useComposerDraftStore } from "~/composerDraftStore";
import { hostHandle } from "~/hosts/hostScope";
import { deleteHostThread } from "~/hosts/hostThreadCreate";
import { deleteActiveThreadFromClient } from "~/lib/activeThreadDelete";
import { releaseOrphanedWorktreeAfterArchive } from "~/lib/archiveThreadWorktreeCleanup";
import { gitRemoveWorktreeMutationOptions } from "~/lib/gitReactQuery";
import { archiveThreadFromClient } from "~/lib/threadArchive";
import { usePinnedThreadsStore } from "~/pinnedThreadsStore";
import { useSplitViewStore } from "~/splitViewStore";
import { useTerminalStateStore } from "~/terminalStateStore";
import { getThreadFromState } from "~/threadDerivation";
import { ARCHIVE_UNDO_TOAST_DURATION_MS } from "./useSidebarThreadActions";

/** Drops what this client keeps for a host's thread once the host deleted it. */
export function dropHostThreadClientState(
  hostId: HostId,
  thread: { readonly id: ThreadId; readonly projectId: ProjectId },
): void {
  const scopedId = scopeThread(hostId, thread.id);
  usePinnedThreadsStore.getState().unpinThread(scopedId);
  const drafts = useComposerDraftStore.getState();
  drafts.clearDraftThread(scopedId);
  drafts.clearProjectDraftThreadById(thread.projectId, scopedId);
  useTerminalStateStore.getState().clearTerminalState(scopedId);
  useSplitViewStore.getState().removeThreadFromSplitViews(hostId, thread.id);
}

/** Resolves with the errors of the threads that could not be removed. The caller confirms first. */
export function useRemoveHostThreads(): (
  action: "archive" | "delete",
  hostId: HostId,
  threadIds: readonly ThreadId[],
) => Promise<unknown[]> {
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const router = useRouter();
  const { settings } = useAppSettings();

  return async (action, hostId, threadIds) => {
    const host = hostHandle(hostId);
    const removing = new Set(threadIds);
    const removed = new Set<ThreadId>();
    const errors: unknown[] = [];
    // The list no longer has them afterwards.
    const threadsBefore = Object.values(host.store.getState().sidebarThreadSummaryById);
    const removeWorktree = (worktree: GitRemoveWorktreeInput) =>
      queryClient
        .getMutationCache()
        .build(queryClient, gitRemoveWorktreeMutationOptions({ queryClient, hostId }))
        .execute(worktree);

    const archive = async (threadId: ThreadId) => {
      const archiveSequence = await archiveThreadFromClient(
        host.requireApi().orchestration,
        threadId,
      );
      removed.add(threadId);
      if (!settings.archiveDeletesOrphanedWorktree) return;
      // The grace period this computer's bulk archive has, for the provider and terminals to stop.
      globalThis.setTimeout(
        () =>
          void releaseOrphanedWorktreeAfterArchive({
            threadId,
            archiveSequence,
            store: host.store,
            enabled: true,
            removeWorktree,
          }),
        ARCHIVE_UNDO_TOAST_DURATION_MS,
      );
    };
    const remove = async (threadId: ThreadId) => {
      if (removed.has(threadId)) return;
      if (!getThreadFromState(host.store.getState(), threadId)) {
        await deleteHostThread(hostId, threadId);
        removed.add(threadId);
        return;
      }
      await deleteActiveThreadFromClient({
        host,
        threadId,
        includeSubagentDescendants: true,
        deletedThreadIds: removing,
        onDeleted: ({ thread }) => {
          removed.add(thread.id);
          dropHostThreadClientState(hostId, thread);
        },
        removeWorktree,
      });
    };

    // One at a time: a delete may ask about its worktree.
    for (const threadId of threadIds) {
      await (action === "archive" ? archive(threadId) : remove(threadId)).catch(
        (error: unknown) => {
          errors.push(error);
        },
      );
    }

    const routeParam = router.state.matches
      .map((match) => (match.params as { threadId?: unknown }).threadId)
      .find((param) => typeof param === "string");
    const openId = [...removed].find((threadId) => scopeThread(hostId, threadId) === routeParam);
    if (openId === undefined) return errors;
    const fallback = getFallbackThreadIdAfterDelete({
      threads: threadsBefore.filter(
        (thread) =>
          thread.id === openId ||
          (!thread.archivedAt &&
            !isSidechatThread(thread) &&
            !thread.parentThreadId &&
            thread.snoozedUntil == null),
      ),
      deletedThreadId: openId,
      deletedThreadIds: removed,
      sortOrder: settings.sidebarThreadSortOrder,
      attentionFirst: settings.sidebarThreadAttentionFirst,
    });
    if (fallback) {
      void navigate({
        to: "/$threadId",
        params: { threadId: threadRouteParam(hostId, fallback) },
        replace: true,
      });
    } else void navigate({ to: "/" });
    return errors;
  };
}
