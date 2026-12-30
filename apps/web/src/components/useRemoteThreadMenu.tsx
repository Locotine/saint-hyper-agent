// FILE: useRemoteThreadMenu.tsx
// Purpose: A remote host's thread actions (rename, pin, snooze, handoff, fork, archive, delete)
//          and the right-click menu that offers them, shared by every surface that shows the
//          thread: its sidebar row and its open tab. Same rows and wording as this computer's.
// Layer: Sidebar UI
// Exports: useRemoteThreadMenu, resolveHostThreadStatus, markHostThreadUnread, confirmDialog
// Requires: a HostScope for `hostId` around the caller.

import { ProjectId, type ProjectAgentSummary, type ThreadId } from "@saint/contracts";
import { LOCAL_HOST_ID, scopeThread, threadRouteParam, type HostId } from "@saint/shared/hostId";
import { isSidechatThread } from "@saint/shared/sidechatThread";
import { resolveThreadWorkspaceCwd } from "@saint/shared/threadEnvironment";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { useState, type ReactNode } from "react";

import { getProviderInstanceOptions, useAppSettings } from "~/appSettings";
import { toastManager } from "~/components/ui/toast";
import { useCopyPathToClipboard, useCopyThreadIdToClipboard } from "~/hooks/useCopyToClipboard";
import { useReadRouteThreadId } from "~/hooks/useOpenThreadTabs";
import { useProviderStatusesForLocalConfig } from "~/hooks/useProviderStatusesForLocalConfig";
import { dropHostThreadClientState } from "~/hooks/useRemoveHostThreads";
import { ARCHIVE_UNDO_TOAST_DURATION_MS } from "~/hooks/useSidebarThreadActions";
import { useThreadHandoff } from "~/hooks/useThreadHandoff";
import { apiFor, hostHandle } from "~/hosts/hostScope";
import { hostStores } from "~/hosts/hostStores";
import { updateHostThreadMeta } from "~/hosts/hostThreadCreate";
import { followHostThread, isRemoteHostThreadFollowed } from "~/hosts/hostThreadDetail";
import { deleteActiveThreadFromClient } from "~/lib/activeThreadDelete";
import { releaseOrphanedWorktreeAfterArchive } from "~/lib/archiveThreadWorktreeCleanup";
import { getActiveComposerSendThreadIds } from "~/lib/composerSendOwnership";
import { gitRemoveWorktreeMutationOptions } from "~/lib/gitReactQuery";
import { openPathInThreadTerminal } from "~/lib/openPathInThreadTerminal";
import { resolveProviderInstancesForHost } from "~/lib/providerAvailability";
import {
  archiveThreadFromClient,
  isThreadAlreadyUnarchivedError,
  unarchiveThreadFromClient,
} from "~/lib/threadArchive";
import type { ThreadContextMenuOptions } from "~/lib/threadContextMenu";
import { buildThreadContextMenuItems } from "~/lib/threadContextMenuItems";
import { canForkThread, dispatchThreadFork } from "~/lib/threadFork";
import {
  canContinueThreadHandoff,
  canCreateThreadHandoff,
  resolveAvailableHandoffTargets,
  resolveThreadHandoffAvailability,
} from "~/lib/threadHandoff";
import {
  SNOOZE_PRESETS,
  dispatchThreadSnoozedUntil,
  formatSnoozeDeadline,
  resolveSnoozeDeadline,
} from "~/lib/threadSnooze";
import { randomUUID } from "~/lib/utils";
import { usePinnedThreadsStore } from "~/pinnedThreadsStore";
import { getThreadFromState } from "~/threadDerivation";
import type { SidebarThreadSummary } from "~/types";
import { showReactContextMenu } from "./ReactContextMenu";
import { RenameThreadDialog } from "./RenameThreadDialog";
import {
  canSnoozeSidebarThread,
  getFallbackThreadIdAfterDelete,
  resolveThreadStatusPill,
  type ThreadStatusPill,
} from "./Sidebar.logic";
import { readSidebarUiStateSnapshot, setDismissedThreadStatusKey } from "./Sidebar.uiState";
import { SnoozeUntilDialog } from "./SnoozeUntilDialog";

const NO_THREAD_IDS: ReadonlySet<string> = new Set();
const NO_PROJECT_IDS: ReadonlySet<ProjectId> = new Set();
const NO_PROJECT_SUMMARIES: ReadonlyMap<
  ProjectId,
  Pick<ProjectAgentSummary, "memberThreadIds">
> = new Map();

export interface RemoteThreadActionOptions {
  /** Replaces the default "open another chat" once the thread is archived or deleted. */
  readonly onRemoved?: (() => void) | undefined;
}

/** The status pill of a host's thread, by the same rules as this computer's rows. */
export function resolveHostThreadStatus(
  hostId: HostId,
  summary: SidebarThreadSummary,
  dismissedKeys: Readonly<Record<string, string>>,
): ThreadStatusPill | null {
  return resolveThreadStatusPill({
    thread: { ...summary, dismissedStatusKey: dismissedKeys[scopeThread(hostId, summary.id)] },
    hasPendingApprovals: summary.hasPendingApprovals,
    hasPendingUserInput: summary.hasPendingUserInput,
    isPreparingWorktree:
      getActiveComposerSendThreadIds().has(summary.id) &&
      summary.envMode === "worktree" &&
      summary.latestTurn === null &&
      summary.session === null,
  });
}

export function markHostThreadUnread(hostId: HostId, threadId: ThreadId): void {
  setDismissedThreadStatusKey(scopeThread(hostId, threadId), null);
  hostHandle(hostId).store.getState().markThreadUnread(threadId);
}

/** Asks with this computer's native dialog, whichever host the thread lives on. */
export async function confirmDialog(message: string): Promise<boolean> {
  const api = apiFor(LOCAL_HOST_ID);
  return api ? api.dialogs.confirm(message) : window.confirm(message);
}

/**
 * The thread's detail (messages), which Fork and Handoff need, and a stop function. A thread
 * that has not run has none to load; one that is open already has it and keeps its own stream.
 */
async function loadThreadDetail(hostId: HostId, summary: SidebarThreadSummary) {
  const store = hostHandle(hostId).store;
  const read = () => getThreadFromState(store.getState(), summary.id);
  const loaded = () => (read()?.messages.length ?? 0) > 0;
  const api = apiFor(hostId);
  if (loaded() || summary.latestTurn === null || !api) return { thread: read(), stop: () => {} };
  const stop = followHostThread({
    api: api.orchestration,
    store,
    threadId: summary.id,
    // "Open path in terminal" opens the thread while the menu still follows it.
    streamIsShared: () => isRemoteHostThreadFollowed(hostId, summary.id),
  });
  await new Promise<void>((resolve) => {
    const timer = window.setTimeout(done, 1_500);
    const unsubscribe = store.subscribe(() => {
      if (loaded()) done();
    });
    function done() {
      window.clearTimeout(timer);
      unsubscribe();
      resolve();
    }
  });
  return { thread: read(), stop };
}

export function useRemoteThreadMenu(input: { hostId: HostId; host: string }): {
  openMenu: (
    threadId: ThreadId,
    position: { x: number; y: number },
    options?: ThreadContextMenuOptions & RemoteThreadActionOptions,
  ) => Promise<void>;
  rename: (threadId: ThreadId) => void;
  togglePinned: (threadId: ThreadId) => void;
  archiveThread: (threadId: ThreadId, options?: RemoteThreadActionOptions) => void;
  deleteThread: (threadId: ThreadId, options?: RemoteThreadActionOptions) => void;
  /** The rename and snooze dialogs; render it next to the surface. */
  dialogs: ReactNode;
} {
  const { hostId, host } = input;
  const navigate = useNavigate();
  const readRouteThreadId = useReadRouteThreadId();
  const { settings } = useAppSettings();
  const providerStatuses = useProviderStatusesForLocalConfig(hostId);
  const { continueThreadHandoff, createThreadHandoff, createTranscriptHandoff } =
    useThreadHandoff();
  const removeWorktreeMutation = useMutation(
    gitRemoveWorktreeMutationOptions({ queryClient: useQueryClient(), hostId }),
  );
  const copyPath = useCopyPathToClipboard();
  const copyThreadId = useCopyThreadIdToClipboard();
  const [dialog, setDialog] = useState<{ kind: "rename" | "snooze"; threadId: ThreadId } | null>(
    null,
  );

  const summaryOf = (threadId: ThreadId): SidebarThreadSummary | undefined =>
    hostStores.peek(hostId)?.getState().sidebarThreadSummaryById[threadId];
  const isPinnedThread = (threadId: ThreadId) =>
    usePinnedThreadsStore.getState().pinnedThreadIds.includes(scopeThread(hostId, threadId)) ||
    summaryOf(threadId)?.isPinned === true;
  const fail = (title: string, error: unknown) =>
    toastManager.add({
      type: "error",
      title,
      description: error instanceof Error ? error.message : String(error),
    });

  const togglePinned = (threadId: ThreadId) => {
    const scopedId = scopeThread(hostId, threadId);
    const pins = usePinnedThreadsStore.getState();
    const next = !isPinnedThread(threadId);
    if (next) pins.pinThread(scopedId);
    else pins.unpinThread(scopedId);
    void updateHostThreadMeta(hostId, threadId, { isPinned: next }).catch((error: unknown) => {
      if (next) pins.unpinThread(scopedId);
      else pins.pinThread(scopedId);
      fail(`Could not ${next ? "pin" : "unpin"} the thread on ${host}`, error);
    });
  };

  /** Where to go once `threadId` is gone. Read before it goes: the list no longer has it after. */
  const planLeave = (threadId: ThreadId, options: RemoteThreadActionOptions | undefined) => {
    const fallback = getFallbackThreadIdAfterDelete({
      threads: Object.values(hostHandle(hostId).store.getState().sidebarThreadSummaryById).filter(
        (thread) =>
          thread.id === threadId ||
          (!thread.archivedAt &&
            !isSidechatThread(thread) &&
            !thread.parentThreadId &&
            thread.snoozedUntil == null),
      ),
      deletedThreadId: threadId,
      sortOrder: settings.sidebarThreadSortOrder,
      attentionFirst: settings.sidebarThreadAttentionFirst,
    });
    return () => {
      if (options?.onRemoved) options.onRemoved();
      else if (readRouteThreadId() !== threadId) return;
      else if (fallback) {
        void navigate({
          to: "/$threadId",
          params: { threadId: threadRouteParam(hostId, fallback) },
          replace: true,
        });
      } else void navigate({ to: "/" });
    };
  };

  const deleteThread = (threadId: ThreadId, options?: RemoteThreadActionOptions) =>
    void (async () => {
      const summary = summaryOf(threadId);
      if (!summary) return;
      if (settings.confirmThreadDelete) {
        const message = [
          `Delete thread "${summary.title}"?`,
          "This permanently clears conversation history for this thread.",
        ].join("\n");
        if (!(await confirmDialog(message))) return;
      }
      const leave = planLeave(threadId, options);
      try {
        // Same sequence as this computer's threads, including the offer to delete a worktree
        // nothing else uses.
        await deleteActiveThreadFromClient({
          host: hostHandle(hostId),
          threadId,
          onDeleted: ({ thread }) => {
            dropHostThreadClientState(hostId, thread);
            leave();
          },
          removeWorktree: (worktree) => removeWorktreeMutation.mutateAsync(worktree),
        });
      } catch (error) {
        fail(`Could not delete the thread on ${host}`, error);
      }
    })();

  const restoreArchived = async (threadId: ThreadId, reopen: boolean) => {
    try {
      await unarchiveThreadFromClient(hostHandle(hostId).requireApi().orchestration, threadId);
    } catch (error) {
      if (!isThreadAlreadyUnarchivedError(error, threadId)) {
        fail("Could not restore thread", error);
        return false;
      }
    }
    if (reopen) {
      void navigate({
        to: "/$threadId",
        params: { threadId: threadRouteParam(hostId, threadId) },
        replace: true,
      });
    }
    return true;
  };

  // Same confirmation and Undo as this computer's rows (`confirmAndArchiveThread`).
  const archiveThread = (threadId: ThreadId, options?: RemoteThreadActionOptions) =>
    void (async () => {
      const summary = summaryOf(threadId);
      if (!summary) return;
      if (settings.confirmThreadArchive) {
        const message = [
          `Archive thread "${summary.title}"?`,
          "Archived threads are hidden from the sidebar but can be restored later.",
        ].join("\n");
        if (!(await confirmDialog(message))) return;
      }
      const leave = planLeave(threadId, options);
      const wasOpen = readRouteThreadId() === threadId;
      let archiveSequence: number;
      try {
        archiveSequence = await archiveThreadFromClient(
          hostHandle(hostId).requireApi().orchestration,
          threadId,
        );
      } catch (error) {
        fail(`Could not archive the thread on ${host}`, error);
        return;
      }
      leave();
      // Once, and only when the toast goes without Undo: pressing it keeps the worktree.
      let settled = false;
      const releaseWorktree = () => {
        if (settled) return;
        settled = true;
        void releaseOrphanedWorktreeAfterArchive({
          threadId,
          archiveSequence,
          store: hostHandle(hostId).store,
          enabled: settings.archiveDeletesOrphanedWorktree,
          removeWorktree: (worktree) => removeWorktreeMutation.mutateAsync(worktree),
        });
      };
      toastManager.add({
        id: `archive-undo:${threadId}:${randomUUID()}`,
        timeout: 0,
        onClose: releaseWorktree,
        data: {
          allowCrossThreadVisibility: true,
          dismissAfterVisibleMs: ARCHIVE_UNDO_TOAST_DURATION_MS,
          archiveUndo: {
            onNoUndo: releaseWorktree,
            onUndo: async () => {
              settled = true;
              const restored = await restoreArchived(threadId, wasOpen);
              // A failed Undo leaves the thread archived; the toast may still release it.
              if (!restored) settled = false;
              return restored;
            },
            onViewArchived: () => {
              void navigate({ to: "/settings", search: { section: "archived" } });
            },
          },
        },
      });
    })();

  const snooze = (threadId: ThreadId, until: Date | null) => {
    const previous = summaryOf(threadId)?.snoozedUntil ?? null;
    const update = (deadline: string | null) =>
      dispatchThreadSnoozedUntil(threadId, deadline, apiFor(hostId));
    const leave = planLeave(threadId, undefined);
    void update(until?.toISOString() ?? null).then((confirmed) => {
      if (!confirmed || !until) return;
      toastManager.add({
        id: `snooze-undo:${threadId}:${randomUUID()}`,
        timeout: 0,
        data: {
          allowCrossThreadVisibility: true,
          dismissAfterVisibleMs: ARCHIVE_UNDO_TOAST_DURATION_MS,
          archiveUndo: {
            message: `Snoozed until ${formatSnoozeDeadline(until.toISOString())}`,
            onUndo: () => update(previous),
          },
        },
      });
      leave();
    });
  };

  const openMenu = async (
    threadId: ThreadId,
    position: { x: number; y: number },
    options?: ThreadContextMenuOptions & RemoteThreadActionOptions,
  ) => {
    const summary = summaryOf(threadId);
    if (!summary) return;
    const scopedId = scopeThread(hostId, threadId);
    const isPinned = isPinnedThread(threadId);
    const status = resolveHostThreadStatus(
      hostId,
      summary,
      readSidebarUiStateSnapshot().dismissedThreadStatusKeyByThreadId,
    );
    const extraItems = options?.extraItems ?? [];
    // Only leaf rows resolve the menu; a parent row just opens its submenu.
    const extraItemIds = new Set(
      extraItems.flatMap((item) => item.children?.map((child) => child.id) ?? [item.id]),
    );
    const detail = await loadThreadDetail(hostId, summary);
    try {
      const { thread } = detail;
      const project = hostHandle(hostId)
        .store.getState()
        .projects.find((candidate) => candidate.id === summary.projectId);
      const availability = resolveThreadHandoffAvailability({
        isGroupContainer: false,
        isCoordinatorThread: false,
      });
      const canHandoff =
        thread !== undefined &&
        availability.providerHandoff &&
        canCreateThreadHandoff({
          thread,
          hasPendingApprovals: summary.hasPendingApprovals,
          hasPendingUserInput: summary.hasPendingUserInput,
        });
      const handoffInput = thread
        ? {
            sourceProvider: thread.modelSelection.provider,
            sourceProviderInstanceId:
              thread.session?.providerInstanceId ?? thread.modelSelection.instanceId,
            providerInstances: resolveProviderInstancesForHost({
              hostId,
              localProviderInstances: getProviderInstanceOptions(settings),
              providerStatuses,
            }),
            providerStatuses,
          }
        : null;
      const handoffTargets =
        canHandoff && handoffInput ? resolveAvailableHandoffTargets(handoffInput) : [];
      const continueHandoffTargets = thread
        ? handoffTargets.filter((target) =>
            canContinueThreadHandoff({
              sourceProvider: thread.modelSelection.provider,
              targetProvider: target.provider,
            }),
          )
        : [];
      const transcriptHandoffTargets =
        canHandoff && handoffInput
          ? resolveAvailableHandoffTargets({ ...handoffInput, includeSource: true })
          : [];
      const workspacePath = resolveThreadWorkspaceCwd({
        projectCwd: project?.cwd ?? null,
        envMode: summary.envMode,
        worktreePath: summary.worktreePath,
      });
      const clicked = await showReactContextMenu(
        buildThreadContextMenuItems({
          isPinned,
          hasDismissibleNotification: status?.dismissible === true,
          canSnooze: canSnoozeSidebarThread({
            thread: summary,
            groupProjectIds: NO_PROJECT_IDS,
            summariesByProjectId: NO_PROJECT_SUMMARIES,
            coordinatorThreadIds: NO_THREAD_IDS,
            membersLoaded: true,
          }),
          isSnoozed: summary.snoozedUntil != null,
          continueHandoffTargets,
          handoffTargets,
          transcriptHandoffTargets,
          canFork:
            thread !== undefined && canForkThread({ thread, handoffAvailability: availability }),
          hasWorkspacePath: Boolean(workspacePath),
          extraItems,
          // A hub links a project on this computer; it has no meaning for a host's project.
          hubItems: [],
          isSubagent: Boolean(summary.parentThreadId),
        }),
        position,
      );
      if (clicked === null) return;
      if (extraItemIds.has(clicked)) {
        await options?.onExtraAction?.(clicked);
        return;
      }
      const store = hostHandle(hostId).store;
      const handoffLabels = new Map(
        [...handoffTargets, ...transcriptHandoffTargets].map((target) => [
          target.instanceId,
          target,
        ]),
      );
      const targetOf = (prefix: string) => handoffLabels.get(clicked.slice(prefix.length) as never);
      if (clicked === "rename") setDialog({ kind: "rename", threadId });
      else if (clicked === "toggle-pin") togglePinned(threadId);
      else if (clicked === "mark-unread") markHostThreadUnread(hostId, threadId);
      else if (clicked === "clear-notification") {
        if (status?.label === "Completed") {
          store
            .getState()
            .markThreadVisited(threadId, summary.latestTurn?.completedAt ?? undefined);
        } else if (status?.label === "Reminder") {
          store.getState().markThreadVisited(threadId, summary.snoozeReminderAt ?? undefined);
        } else if (status?.dismissalKey) {
          setDismissedThreadStatusKey(scopedId, status.dismissalKey);
        }
      } else if (clicked === "snooze-cancel") snooze(threadId, null);
      else if (clicked === "snooze-custom") setDialog({ kind: "snooze", threadId });
      else if (SNOOZE_PRESETS.some((preset) => preset.id === clicked)) {
        const preset = SNOOZE_PRESETS.find((candidate) => candidate.id === clicked);
        if (preset) snooze(threadId, resolveSnoozeDeadline(preset.duration, Date.now()));
      } else if (clicked === "copy-path" || clicked === "open-path-in-terminal") {
        const api = apiFor(hostId);
        if (!workspacePath || !api) {
          toastManager.add({
            type: "error",
            title: "Path unavailable",
            description: "This thread does not have a workspace path.",
          });
        } else if (clicked === "copy-path") copyPath(workspacePath);
        else {
          await navigate({ to: "/$threadId", params: { threadId: scopedId } });
          await openPathInThreadTerminal({
            api,
            scopedThreadId: scopedId,
            threadId,
            path: workspacePath,
          });
        }
      } else if (clicked === "copy-thread-id") copyThreadId(threadId);
      else if (clicked === "fork:local" || clicked === "fork:worktree") {
        if (!thread) return;
        const api = hostHandle(hostId).requireApi();
        await dispatchThreadFork({
          api,
          sourceThread: thread,
          target: clicked === "fork:worktree" ? "worktree" : "local",
          rootBranch: null,
          modelSelection: thread.modelSelection,
          runtimeMode: thread.runtimeMode,
          interactionMode: thread.interactionMode,
        })
          .then(async (nextThreadId) => {
            store.getState().syncServerShellSnapshot(await api.orchestration.getShellSnapshot());
            await navigate({
              to: "/$threadId",
              params: { threadId: scopeThread(hostId, nextThreadId) },
            });
          })
          .catch((error: unknown) => fail("Could not fork thread", error));
      } else if (clicked.startsWith("handoff-here:") && thread) {
        const target = targetOf("handoff-here:");
        if (target)
          await continueThreadHandoff(thread, target.provider, target.instanceId).catch(
            (error: unknown) => fail("Could not hand off this thread", error),
          );
      } else if (clicked.startsWith("handoff-transcript:") && thread) {
        const target = targetOf("handoff-transcript:");
        if (target)
          await createTranscriptHandoff(thread, target.provider, target.instanceId).catch(
            (error: unknown) => fail("Could not start the transcript handoff", error),
          );
      } else if (clicked.startsWith("handoff:") && thread) {
        const target = targetOf("handoff:");
        if (target)
          await createThreadHandoff(thread, target.provider, target.instanceId).catch(
            (error: unknown) => fail("Could not create handoff thread", error),
          );
      } else if (clicked === "archive") archiveThread(threadId, options);
      else if (clicked === "delete") deleteThread(threadId, options);
    } finally {
      detail.stop();
    }
  };

  const dialogSummary = dialog ? summaryOf(dialog.threadId) : undefined;
  const closeDialog = (open: boolean) => {
    if (!open) setDialog(null);
  };
  const dialogs =
    !dialog || !dialogSummary ? null : dialog.kind === "rename" ? (
      <RenameThreadDialog
        open
        currentTitle={dialogSummary.title}
        onOpenChange={closeDialog}
        onSave={async (title) => {
          const trimmed = title.trim();
          if (trimmed.length === 0 || trimmed === dialogSummary.title) return;
          await updateHostThreadMeta(hostId, dialog.threadId, { title: trimmed }).catch(
            (error: unknown) => fail(`Could not rename the thread on ${host}`, error),
          );
        }}
      />
    ) : (
      <SnoozeUntilDialog
        open
        currentSnoozedUntil={dialogSummary.snoozedUntil ?? null}
        onOpenChange={closeDialog}
        onSnooze={(deadline) =>
          snooze(dialog.threadId, resolveSnoozeDeadline(deadline, Date.now()))
        }
      />
    );

  return {
    openMenu,
    rename: (threadId) => setDialog({ kind: "rename", threadId }),
    togglePinned,
    archiveThread,
    deleteThread,
    dialogs,
  };
}
