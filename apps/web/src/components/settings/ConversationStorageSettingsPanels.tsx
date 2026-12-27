// FILE: ConversationStorageSettingsPanels.tsx
// Purpose: Own settings panels for managed worktrees and archived conversations.
// Layer: Settings UI components
// Exports: WorktreesSettingsPanel, ArchivedSettingsPanel

import type { ProjectId, ThreadId } from "@saint/contracts";
import { LOCAL_HOST_ID } from "@saint/shared/hostId";
import { pluralize } from "@saint/shared/text";
import { createSubagentDescendantCollector } from "@saint/shared/threadHierarchy";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useCallback, useMemo, useState, useSyncExternalStore } from "react";

import { Badge } from "~/components/ui/badge";
import { Button } from "~/components/ui/button";
import { useRemoteSshState } from "~/hooks/useRemoteSshState";
import { apiFor } from "~/hosts/hostApi";
import { HostScope, useHostId } from "~/hosts/hostScope";
import { hostStores, useRemoteHostIds } from "~/hosts/hostStores";
import { gitRemoveWorktreeMutationOptions } from "~/lib/gitReactQuery";
import { ArchiveIcon, ServerIcon } from "~/lib/icons";
import { deleteArchivedThreadsFromClient } from "~/lib/archivedThreadDelete";
import { formatRelativeTime } from "~/lib/relativeTime";
import { serverQueryKeys, serverWorktreesQueryOptions } from "~/lib/serverReactQuery";
import { unarchiveThreadFromClient } from "~/lib/threadArchive";
import {
  cleanUpInactiveThreadsAcrossHosts,
  formatCleanupStatusSummary,
  summarizeCleanupCandidates,
  THREAD_RETENTION_UNUSED_DAYS,
  type CleanupHostTarget,
} from "~/lib/threadCleanup";
import { cn } from "~/lib/utils";
import { ensureLocalNativeApi, readLocalNativeApi } from "~/nativeApi";
import { usePinnedThreadsStore } from "~/pinnedThreadsStore";
import { SETTINGS_CARD_ROW_DESCRIPTION_CLASS_NAME } from "~/settingsPanelStyles";
import { useStore } from "~/store";
import type { AppState } from "~/storeState";
import { createThreadShellsSelector } from "~/storeSelectors";
import {
  formatWorktreePathForDisplay,
  indexThreadsByWorktree,
  isThreadAssociatedWithWorktree,
} from "~/worktreeCleanup";
import { toastManager } from "../ui/toast";
import { remoteHostAlias } from "./remoteHostsSettingsModel";
import {
  SettingsEmptyState,
  SettingsListRow,
  SettingsRow,
  SettingsSection,
} from "./SettingsPanelPrimitives";

type ArchivedSortableThread = {
  id: string;
  archivedAt?: string | null | undefined;
  updatedAt?: string | null | undefined;
  createdAt: string;
};

function compareArchivedThreads(left: ArchivedSortableThread, right: ArchivedSortableThread) {
  const leftKey = left.archivedAt ?? left.updatedAt ?? left.createdAt;
  const rightKey = right.archivedAt ?? right.updatedAt ?? right.createdAt;
  return rightKey.localeCompare(leftKey) || right.id.localeCompare(left.id);
}

function WorktreesStatus(props: { children: string; error?: boolean }) {
  return (
    <SettingsEmptyState layout="status" tone={props.error ? "destructive" : "muted"}>
      {props.children}
    </SettingsEmptyState>
  );
}

function useRemoveWorktreeMutation() {
  const queryClient = useQueryClient();
  return useMutation(gitRemoveWorktreeMutationOptions({ queryClient }));
}

// Settings keeps every panel mounted. The list only exists while it is shown, so a hidden
// panel reads neither the server nor the store; a running delete outlives the switch.
export function WorktreesSettingsPanel({ active }: { readonly active: boolean }) {
  const removeWorktreeMutation = useRemoveWorktreeMutation();
  return active ? <WorktreesList removeWorktreeMutation={removeWorktreeMutation} /> : null;
}

function WorktreesList({
  removeWorktreeMutation,
}: {
  readonly removeWorktreeMutation: ReturnType<typeof useRemoveWorktreeMutation>;
}) {
  const queryClient = useQueryClient();
  const worktreesQuery = useQuery(serverWorktreesQueryOptions());
  const removeDeletedThreadFromClientState = useStore(
    (store) => store.removeDeletedThreadFromClientState,
  );
  // Shell metadata is enough for association labels and avoids rerendering on transcript ticks.
  const threadShells = useStore(useMemo(() => createThreadShellsSelector(), []));

  const worktreesByWorkspaceRoot = useMemo(() => {
    type WorktreeGroup = {
      workspaceRoot: string;
      worktrees: Array<{
        path: string;
        linkedThreads: typeof threadShells;
      }>;
    };
    const groups: WorktreeGroup[] = [];
    const groupByRoot = new Map<string, WorktreeGroup>();
    const threadsByWorktree = indexThreadsByWorktree(threadShells);
    for (const worktree of worktreesQuery.data?.worktrees ?? []) {
      const nextWorktree = {
        path: worktree.path,
        linkedThreads: threadsByWorktree.get(worktree.path) ?? [],
      };
      const existingGroup = groupByRoot.get(worktree.workspaceRoot);
      if (existingGroup) {
        existingGroup.worktrees.push(nextWorktree);
        continue;
      }
      const group: WorktreeGroup = {
        workspaceRoot: worktree.workspaceRoot,
        worktrees: [nextWorktree],
      };
      groups.push(group);
      groupByRoot.set(worktree.workspaceRoot, group);
    }
    return groups;
  }, [threadShells, worktreesQuery.data?.worktrees]);

  const deleteManagedWorktree = useCallback(
    async (input: { workspaceRoot: string; worktreePath: string }) => {
      const api = readLocalNativeApi() ?? ensureLocalNativeApi();
      const displayName = formatWorktreePathForDisplay(input.worktreePath);
      const snapshot = await api.orchestration.getShellSnapshot().catch(() => null);
      if (snapshot === null) {
        toastManager.add({
          type: "error",
          title: "Could not verify linked conversations",
          description: "Retry once the app reconnects to the server.",
        });
        return;
      }

      const linkedThreads = snapshot.threads.filter((thread) =>
        isThreadAssociatedWithWorktree(thread, input.worktreePath),
      );
      const linkedArchivedThreadIds = linkedThreads
        .filter((thread) => (thread.archivedAt ?? null) !== null)
        .map((thread) => thread.id);
      const linkedActiveThreadCount = linkedThreads.length - linkedArchivedThreadIds.length;
      const linkedConversationCount = linkedThreads.length;
      const confirmed = await api.dialogs.confirm(
        linkedConversationCount > 0
          ? [
              `Delete worktree "${displayName}"?`,
              "",
              `${linkedActiveThreadCount} active and ${linkedArchivedThreadIds.length} archived ${pluralize(linkedConversationCount, "conversation is", "conversations are")} linked to this worktree.`,
              linkedArchivedThreadIds.length > 0
                ? "Archived conversations will be deleted first."
                : "Deleting it can break reopening those chats in the same workspace.",
              "",
              "Delete the worktree anyway?",
            ].join("\n")
          : [`Delete worktree "${displayName}"?`, "This removes the Git worktree from disk."].join(
              "\n",
            ),
      );
      if (!confirmed) return;

      try {
        await deleteArchivedThreadsFromClient({
          api: api.orchestration,
          threadIds: linkedArchivedThreadIds,
          removeDeletedThreadFromClientState,
        });
        await removeWorktreeMutation.mutateAsync({
          cwd: input.workspaceRoot,
          path: input.worktreePath,
          force: true,
        });
        await queryClient.invalidateQueries({ queryKey: serverQueryKeys.worktrees() });
        toastManager.add({
          type: "success",
          title: "Worktree deleted",
          description:
            linkedArchivedThreadIds.length > 0
              ? `${displayName} was removed and ${linkedArchivedThreadIds.length} archived ${pluralize(linkedArchivedThreadIds.length, "conversation")} were deleted.`
              : `${displayName} was removed.`,
        });
      } catch (error) {
        toastManager.add({
          type: "error",
          title: "Could not delete worktree",
          description: error instanceof Error ? error.message : "Unable to delete the worktree.",
        });
      }
    },
    [queryClient, removeDeletedThreadFromClientState, removeWorktreeMutation],
  );

  if (worktreesQuery.isLoading) {
    return <WorktreesStatus>Loading managed worktrees...</WorktreesStatus>;
  }
  if (worktreesQuery.isError) {
    return (
      <WorktreesStatus error>
        {worktreesQuery.error instanceof Error
          ? worktreesQuery.error.message
          : "Unable to load worktrees."}
      </WorktreesStatus>
    );
  }
  if (worktreesByWorkspaceRoot.length === 0) {
    return <WorktreesStatus>No app-managed worktrees found yet.</WorktreesStatus>;
  }

  return (
    <div className="space-y-6">
      {worktreesByWorkspaceRoot.map((group) => (
        <SettingsSection key={group.workspaceRoot} title={group.workspaceRoot}>
          {group.worktrees.map((worktree) => (
            <SettingsListRow
              key={worktree.path}
              align="start"
              title="Worktree"
              description={
                <div className="space-y-2">
                  <div
                    className={cn(SETTINGS_CARD_ROW_DESCRIPTION_CLASS_NAME, "truncate font-mono")}
                  >
                    {worktree.path}
                  </div>
                  <div className="space-y-1">
                    <div className="text-ui-sm font-medium text-muted-foreground">
                      Conversations
                    </div>
                    {worktree.linkedThreads.length > 0 ? (
                      <div className="space-y-1">
                        {worktree.linkedThreads.map((thread) => (
                          <div
                            key={thread.id}
                            className={cn(
                              SETTINGS_CARD_ROW_DESCRIPTION_CLASS_NAME,
                              "text-foreground",
                            )}
                          >
                            {thread.title}
                          </div>
                        ))}
                      </div>
                    ) : (
                      <div className={SETTINGS_CARD_ROW_DESCRIPTION_CLASS_NAME}>
                        No conversations linked to this worktree.
                      </div>
                    )}
                  </div>
                </div>
              }
              actions={
                <div className="flex flex-col items-end gap-2">
                  <Button
                    size="xs"
                    variant="destructive"
                    disabled={removeWorktreeMutation.isPending}
                    onClick={() =>
                      void deleteManagedWorktree({
                        workspaceRoot: group.workspaceRoot,
                        worktreePath: worktree.path,
                      })
                    }
                  >
                    Delete
                  </Button>
                  {worktree.linkedThreads.length > 0 ? (
                    <p
                      className={cn(
                        SETTINGS_CARD_ROW_DESCRIPTION_CLASS_NAME,
                        "max-w-40 text-right",
                      )}
                    >
                      Linked conversations exist. Deleting will ask for confirmation.
                    </p>
                  ) : null}
                </div>
              }
            />
          ))}
        </SettingsSection>
      ))}
    </div>
  );
}

/** True when the host's store holds at least one archived thread. */
function hasArchivedThreads(state: AppState): boolean {
  return (state.threadIds ?? []).some(
    (threadId) => state.threadShellById?.[threadId]?.archivedAt != null,
  );
}

function ArchivedHostBadge({
  hostLabel,
  includeHostName = false,
}: {
  readonly hostLabel: string | null;
  readonly includeHostName?: boolean;
}) {
  if (hostLabel === null) {
    return (
      <Badge variant="secondary" size="sm">
        Local
      </Badge>
    );
  }
  return (
    <Badge variant="info" size="sm">
      <ServerIcon aria-hidden className="size-3" />
      <span>{includeHostName ? `Remote · ${hostLabel}` : "Remote"}</span>
    </Badge>
  );
}

export function ArchivedSettingsPanel({ active }: { readonly active: boolean }) {
  // Held here so leaving the page during a cleanup and coming back cannot start a second one.
  const [isCleaningUp, setIsCleaningUp] = useState(false);
  return active ? (
    <ArchivedOverview isCleaningUp={isCleaningUp} setIsCleaningUp={setIsCleaningUp} />
  ) : null;
}

function ArchivedOverview({
  isCleaningUp,
  setIsCleaningUp,
}: {
  readonly isCleaningUp: boolean;
  readonly setIsCleaningUp: (isCleaningUp: boolean) => void;
}) {
  const remoteHostIds = useRemoteHostIds();
  const remoteSshState = useRemoteSshState();
  const pinnedScopedIds = usePinnedThreadsStore((store) => store.pinnedThreadIds);
  const [evaluationNowMs, setEvaluationNowMs] = useState(() => Date.now());

  const overviewKey = useSyncExternalStore(hostStores.subscribe, () => {
    const hostIds = hostStores.hostIds();
    const hosts = hostIds.map((hostId) => ({
      hostId,
      state: hostStores.peek(hostId)?.getState(),
    }));
    const hasArchived = hosts.some(
      (host) => host.state !== undefined && hasArchivedThreads(host.state),
    );
    const cleanup = summarizeCleanupCandidates({
      hosts,
      pinnedScopedIds,
      nowMs: evaluationNowMs,
    });
    return `${hasArchived ? 1 : 0}:${cleanup.localCount}:${cleanup.remoteCount}`;
  });
  const [hasArchivedFlag, localCleanupCountRaw, remoteCleanupCountRaw] = overviewKey.split(":");
  const hasArchived = hasArchivedFlag === "1";
  const localCleanupCount = Number(localCleanupCountRaw ?? 0);
  const remoteCleanupCount = Number(remoteCleanupCountRaw ?? 0);
  const cleanupSummary = useMemo(
    () => ({
      totalCount: localCleanupCount + remoteCleanupCount,
      localCount: localCleanupCount,
      remoteCount: remoteCleanupCount,
      byHost: [],
    }),
    [localCleanupCount, remoteCleanupCount],
  );

  const cleanUpInactiveThreads = useCallback(async () => {
    const localApi = readLocalNativeApi();
    if (!localApi) return;
    const hostTargets: CleanupHostTarget[] = [
      {
        hostId: LOCAL_HOST_ID,
        label: "This computer",
        isRemote: false,
        api: apiFor(LOCAL_HOST_ID) ?? localApi,
        fallbackState: hostStores.peek(LOCAL_HOST_ID)?.getState(),
      },
      ...remoteHostIds.map((hostId) => ({
        hostId,
        label: remoteHostAlias(remoteSshState, hostId) ?? "Remote host",
        isRemote: true,
        api: apiFor(hostId),
        fallbackState: hostStores.peek(hostId)?.getState(),
      })),
    ];

    setIsCleaningUp(true);
    try {
      const result = await cleanUpInactiveThreadsAcrossHosts({
        hosts: hostTargets,
        pinnedScopedIds,
        nowMs: Date.now(),
        confirmDialog: (message) => localApi.dialogs.confirm(message),
      });
      setEvaluationNowMs(Date.now());

      if (result.status === "cancelled") return;
      if (result.status === "nothing-to-clean") {
        toastManager.add({
          type: result.failedHosts.length > 0 ? "warning" : "info",
          title:
            result.failedHosts.length > 0
              ? "Cleanup could not reach some hosts"
              : "Nothing to clean up",
          description:
            result.failedHosts.length > 0
              ? result.failedHosts.map((entry) => `${entry.hostLabel}: ${entry.error}`).join(" · ")
              : `No inactive threads older than ${THREAD_RETENTION_UNUSED_DAYS} days were found.`,
        });
        return;
      }

      const summaryParts = result.hostResults
        .filter((entry) => entry.archivedCount > 0)
        .map((entry) =>
          entry.isRemote
            ? `${entry.archivedCount} on Remote (${entry.hostLabel})`
            : `${entry.archivedCount} on Local`,
        );
      if (result.archivedCount > 0) {
        toastManager.add({
          type: result.failedHosts.length > 0 ? "warning" : "success",
          title: `Archived ${result.archivedCount} inactive ${pluralize(result.archivedCount, "thread")}`,
          description:
            result.failedHosts.length > 0
              ? `${summaryParts.join(" · ")}. Failed: ${result.failedHosts.map((entry) => `${entry.hostLabel} (${entry.error})`).join(", ")}.`
              : `${summaryParts.join(" · ")}. You can restore them anytime below.`,
        });
      } else if (result.failedHosts.length > 0) {
        toastManager.add({
          type: "error",
          title: "Could not clean up inactive threads",
          description: result.failedHosts
            .map((entry) => `${entry.hostLabel}: ${entry.error}`)
            .join(" · "),
        });
      }
    } catch (error) {
      toastManager.add({
        type: "error",
        title: "Could not clean up inactive threads",
        description: error instanceof Error ? error.message : "Unable to clean up threads.",
      });
    } finally {
      setIsCleaningUp(false);
    }
  }, [pinnedScopedIds, remoteHostIds, remoteSshState, setIsCleaningUp]);

  return (
    <div className="space-y-6">
      <SettingsSection title="Cleanup">
        <SettingsRow
          title="Clean up inactive threads"
          description={`Move threads inactive for more than ${THREAD_RETENTION_UNUSED_DAYS} days to Archived. Pinned, snoozed, active, and automation-linked threads are kept. Saint also runs this automatically in the background.`}
          status={formatCleanupStatusSummary(cleanupSummary)}
          control={
            <Button
              size="xs"
              variant="outline"
              disabled={isCleaningUp || cleanupSummary.totalCount === 0}
              onClick={() => void cleanUpInactiveThreads()}
            >
              {isCleaningUp ? "Cleaning up…" : "Clean up now"}
            </Button>
          }
        />
      </SettingsSection>
      {!hasArchived ? (
        <SettingsEmptyState>
          <div className="mx-auto mb-3 flex size-11 items-center justify-center rounded-full border border-border/70 bg-background/70 text-muted-foreground">
            <ArchiveIcon className="size-5" />
          </div>
          <div className="text-ui-lg font-medium text-foreground">No archived threads</div>
          <div className="mt-1 text-ui leading-snug text-muted-foreground">
            Archived threads will appear here and can be restored to the sidebar.
          </div>
        </SettingsEmptyState>
      ) : (
        <>
          <HostArchivedThreads hostLabel={null} />
          {/* Connected hosts' archived threads live in their own stores; each list acts on its host. */}
          {remoteHostIds.map((hostId) => (
            <HostScope key={hostId} hostId={hostId}>
              <HostArchivedThreads
                hostLabel={remoteHostAlias(remoteSshState, hostId) ?? "Remote host"}
              />
            </HostScope>
          ))}
        </>
      )}
    </div>
  );
}

/** One host's archived threads: this computer outside a `HostScope`, otherwise the scoped host. */
function HostArchivedThreads({ hostLabel }: { readonly hostLabel: string | null }) {
  const hostId = useHostId();
  const removeDeletedThreadFromClientState = useStore(
    (store) => store.removeDeletedThreadFromClientState,
  );
  const threadShells = useStore(useMemo(() => createThreadShellsSelector(), []));
  const projects = useStore((store) => store.projects);
  const archivedGroups = useMemo(() => {
    // Represent each archived subtree once. Normally that is a top-level thread;
    // a child whose parent is still active/missing is also a root and must remain
    // visible so legacy retention state can be recovered.
    const archivedThreadIds = new Set(
      threadShells.filter((thread) => thread.archivedAt != null).map((thread) => thread.id),
    );
    const archivedThreads = threadShells.filter((thread) => {
      if (thread.archivedAt == null) return false;
      const parentThreadId = thread.parentThreadId ?? null;
      return parentThreadId === null || !archivedThreadIds.has(parentThreadId);
    });
    const threadsByProjectId = new Map<ProjectId, typeof archivedThreads>();
    for (const thread of archivedThreads) {
      const projectThreads = threadsByProjectId.get(thread.projectId);
      if (projectThreads) projectThreads.push(thread);
      else threadsByProjectId.set(thread.projectId, [thread]);
    }
    const groups: Array<{
      project: (typeof projects)[number] | null;
      threads: typeof archivedThreads;
    }> = [];
    for (const project of projects) {
      const threads = threadsByProjectId.get(project.id);
      if (!threads) continue;
      threadsByProjectId.delete(project.id);
      groups.push({ project, threads: threads.toSorted(compareArchivedThreads) });
    }
    const orphanedThreads = [...threadsByProjectId.values()].flat();
    if (orphanedThreads.length > 0) {
      groups.push({ project: null, threads: orphanedThreads.toSorted(compareArchivedThreads) });
    }
    return groups;
  }, [projects, threadShells]);

  const unarchiveThread = useCallback(
    async (threadId: ThreadId) => {
      const hostApi = apiFor(hostId);
      if (!hostApi) return;
      try {
        await unarchiveThreadFromClient(hostApi.orchestration, threadId);
        toastManager.add({
          type: "success",
          title: "Thread restored",
          description: "The thread has been moved back to the sidebar.",
        });
      } catch (error) {
        toastManager.add({
          type: "error",
          title: "Could not restore thread",
          description: error instanceof Error ? error.message : "Unable to restore the thread.",
        });
      }
    },
    [hostId],
  );

  // Subagent threads are hidden from this list and unreachable without their
  // parent, so deleting the parent removes the whole subtree. Children go
  // first so a mid-flight failure cannot strand them without a parent entry.
  const collectSubtreeDeletionOrder = useCallback(
    (threadIds: readonly ThreadId[]): ThreadId[] => {
      const collectDescendants = createSubagentDescendantCollector(threadShells);
      return threadIds.flatMap((threadId) => [
        ...collectDescendants(threadId)
          .map((thread) => thread.id)
          .toReversed(),
        threadId,
      ]);
    },
    [threadShells],
  );

  const deleteArchivedThread = useCallback(
    async (threadId: ThreadId, threadTitle: string) => {
      const api = readLocalNativeApi();
      const hostApi = apiFor(hostId);
      if (!api || !hostApi) return;
      const confirmed = await api.dialogs.confirm(
        `Permanently delete "${threadTitle}"?\n\nThis will remove the thread and its conversation history forever.`,
      );
      if (!confirmed) return;
      try {
        await deleteArchivedThreadsFromClient({
          api: hostApi.orchestration,
          threadIds: collectSubtreeDeletionOrder([threadId]),
          removeDeletedThreadFromClientState,
        });
        toastManager.add({
          type: "success",
          title: "Thread deleted",
          description: "The archived thread has been permanently removed.",
        });
      } catch (error) {
        toastManager.add({
          type: "error",
          title: "Could not delete thread",
          description: error instanceof Error ? error.message : "Unable to delete the thread.",
        });
      }
    },
    [collectSubtreeDeletionOrder, hostId, removeDeletedThreadFromClientState],
  );

  const archivedThreadCount = archivedGroups.reduce(
    (count, group) => count + group.threads.length,
    0,
  );
  const [isDeletingAll, setIsDeletingAll] = useState(false);
  const deleteAllArchivedThreads = useCallback(async () => {
    const api = readLocalNativeApi();
    const hostApi = apiFor(hostId);
    if (!api || !hostApi) return;
    const rootThreadIds = archivedGroups.flatMap((group) =>
      group.threads.map((thread) => thread.id),
    );
    if (rootThreadIds.length === 0) return;
    const hostQualifier = hostLabel ? ` on ${hostLabel}` : "";
    const confirmed = await api.dialogs.confirm(
      `Permanently delete all ${rootThreadIds.length} archived ${pluralize(rootThreadIds.length, "thread")}${hostQualifier}?\n\nThis will remove them and their conversation history forever.`,
    );
    if (!confirmed) return;
    setIsDeletingAll(true);
    try {
      await deleteArchivedThreadsFromClient({
        api: hostApi.orchestration,
        threadIds: collectSubtreeDeletionOrder(rootThreadIds),
        removeDeletedThreadFromClientState,
      });
      toastManager.add({
        type: "success",
        title: "Archived threads deleted",
        description: `${rootThreadIds.length} archived ${pluralize(rootThreadIds.length, "thread was", "threads were")} permanently removed.`,
      });
    } catch (error) {
      toastManager.add({
        type: "error",
        title: "Could not delete all archived threads",
        description: error instanceof Error ? error.message : "Unable to delete the threads.",
      });
    } finally {
      setIsDeletingAll(false);
    }
  }, [
    archivedGroups,
    collectSubtreeDeletionOrder,
    hostId,
    hostLabel,
    removeDeletedThreadFromClientState,
  ]);

  const handleContextMenu = useCallback(
    async (threadId: ThreadId, threadTitle: string, position: { x: number; y: number }) => {
      const api = readLocalNativeApi();
      if (!api) return;
      const clicked = await api.contextMenu.show(
        [
          { id: "restore", label: "Restore" },
          { id: "delete", label: "Delete", destructive: true },
        ],
        position,
      );
      if (clicked === "restore") {
        await unarchiveThread(threadId);
      } else if (clicked === "delete") {
        await deleteArchivedThread(threadId, threadTitle);
      }
    },
    [deleteArchivedThread, unarchiveThread],
  );

  if (archivedGroups.length === 0) return null;

  return (
    <div className="space-y-6">
      <div className="flex items-center justify-between gap-2">
        <div className="flex min-w-0 flex-wrap items-center gap-2">
          <ArchivedHostBadge hostLabel={hostLabel} />
          <span className="text-ui-sm text-muted-foreground">
            {hostLabel ?? "This computer"} · {archivedThreadCount} archived{" "}
            {pluralize(archivedThreadCount, "thread")}
          </span>
        </div>
        <Button
          size="xs"
          variant="destructive"
          disabled={isDeletingAll}
          onClick={() => void deleteAllArchivedThreads()}
        >
          Delete all
        </Button>
      </div>
      {archivedGroups.map(({ project, threads }) => {
        const projectName = project?.name ?? "Unknown project";
        return (
          <SettingsSection
            key={project?.id ?? "unknown-project"}
            title={projectName}
            action={<ArchivedHostBadge hostLabel={hostLabel} includeHostName />}
          >
            {threads.map((thread) => (
              <SettingsListRow
                key={thread.id}
                title={thread.title}
                description={
                  <span className="flex flex-wrap items-center gap-x-1.5 gap-y-1">
                    <span>{projectName}</span>
                    <span aria-hidden>·</span>
                    <ArchivedHostBadge hostLabel={hostLabel} includeHostName />
                    <span aria-hidden>·</span>
                    <span>{`Archived ${formatRelativeTime(thread.archivedAt ?? thread.createdAt)}`}</span>
                  </span>
                }
                onContextMenu={(event) => {
                  event.preventDefault();
                  void handleContextMenu(thread.id, thread.title, {
                    x: event.clientX,
                    y: event.clientY,
                  });
                }}
                actions={
                  <>
                    <Button
                      size="xs"
                      variant="outline"
                      onClick={() => void unarchiveThread(thread.id)}
                    >
                      Restore
                    </Button>
                    <Button
                      size="xs"
                      variant="destructive"
                      onClick={() => void deleteArchivedThread(thread.id, thread.title)}
                    >
                      Delete
                    </Button>
                  </>
                }
              />
            ))}
          </SettingsSection>
        );
      })}
    </div>
  );
}
