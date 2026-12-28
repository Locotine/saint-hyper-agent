// FILE: deletedThreadClientReconciliation.ts
// Purpose: Keeps thread-delete UI state responsive after the server accepts deletion.
// Layer: Web orchestration helper
// Exports: reconcileDeletedThreadFromClient, reconcileDeletedThreadsFromClient

import type { ThreadId } from "@saint/contracts";
import { scopeLocalThread } from "@saint/shared/hostId";
import { useBrowserStateStore } from "../browserStateStore";
import { composerThreadDraftIsPending, useComposerDraftStore } from "../composerDraftStore";
import { useDiffRenderModeStore } from "../diffRenderModeStore";
import { useDockExplorerBrowseStore } from "../dockExplorerBrowseStore";
import { useOpenThreadTabsStore } from "../openThreadTabsStore";
import { useRightDockStore } from "../rightDockStore";
import { useStore } from "../store";
import { getActiveComposerSendThreadIds } from "./composerSendOwnership";
import { forgetMissingThreadPanels } from "./deletedThreadPanelState";

interface DeletedThreadClientReconciliationInput {
  threadIds: ReadonlyArray<ThreadId>;
  removeDeletedThreadFromClientState: (threadId: ThreadId) => void;
}

interface DeletedThreadClientReconciliationSingleInput extends Omit<
  DeletedThreadClientReconciliationInput,
  "threadIds"
> {
  threadId: ThreadId;
}

export function reconcileDeletedThreadFromClient(
  input: DeletedThreadClientReconciliationSingleInput,
): Promise<void> {
  return reconcileDeletedThreadsFromClient({
    threadIds: [input.threadId],
    removeDeletedThreadFromClientState: input.removeDeletedThreadFromClientState,
  });
}

// Delete reconciliation is intentionally local-only; shell snapshots/events still own
// authoritative refresh and can arrive stale while a delete is propagating.
export async function reconcileDeletedThreadsFromClient(
  input: DeletedThreadClientReconciliationInput,
): Promise<void> {
  const threadIds = [...new Set(input.threadIds)];
  if (threadIds.length === 0) {
    return;
  }

  const activeSendThreadIds = getActiveComposerSendThreadIds();
  const composerDraftStore = useComposerDraftStore.getState();
  const rightDockStore = useRightDockStore.getState();
  const browserStateStore = useBrowserStateStore.getState();
  const dockExplorerBrowseStore = useDockExplorerBrowseStore.getState();
  const openThreadTabsStore = useOpenThreadTabsStore.getState();
  const diffRenderModeStore = useDiffRenderModeStore.getState();

  for (const threadId of threadIds) {
    const scopedThreadId = scopeLocalThread(threadId);
    diffRenderModeStore.removeThread(scopedThreadId);
    rightDockStore.clearThreadDockState(threadId);
    browserStateStore.removeThreadState(threadId);
    dockExplorerBrowseStore.clearThreadBrowseState(threadId);
    openThreadTabsStore.closeThreadTab(scopedThreadId);

    // Prune orphaned empty/preference-only composer drafts for deleted threads,
    // never discarding active/promoting draft threads, active sends, or user content.
    const draft = composerDraftStore.draftsByThreadId[scopedThreadId];
    if (
      draft !== undefined &&
      composerDraftStore.draftThreadsByThreadId[scopedThreadId] === undefined &&
      !activeSendThreadIds.has(threadId) &&
      !composerThreadDraftIsPending(draft) &&
      draft.queuedTurns.length === 0
    ) {
      composerDraftStore.clearDraftThread(scopedThreadId);
    }

    input.removeDeletedThreadFromClientState(threadId);
  }
  forgetMissingThreadPanels(useStore, threadIds);
}
