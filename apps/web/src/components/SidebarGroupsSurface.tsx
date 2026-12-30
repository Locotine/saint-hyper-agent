// FILE: SidebarGroupsSurface.tsx
// Purpose: Groups sidebar surface — a "New group" action plus one expandable row per
//          group container (coordinator row first, then the group's chats). Threads in a
//          group are started by its coordinator. Replaces the old flat Studio list.
// Layer: Web component
// Exports: SidebarGroupsSurface

import { useEffect, useMemo, useState, type ReactNode } from "react";
import type { ProjectId, ThreadId } from "@saint/contracts";

import { createGroupProject, findLegacyStudioContainerForAdoption } from "../lib/groupProjects";
import { useHubsNeedingAttention } from "../hooks/useHubsNeedingAttention";
import { NewThreadIcon } from "../lib/icons";
import { newCommandId } from "../lib/utils";
import { readLocalNativeApi } from "../nativeApi";
import { usePinnedProjectAgentsStore } from "../pinnedProjectAgentsStore";
import { useStore } from "../store";
import type { SidebarThreadSummary } from "../types";
import { useWorkspacePathsStore } from "../workspacePathsStore";

import { resolveSidebarProjectRowLabel, type SidebarDerivedProjectData } from "./Sidebar.logic";
import { ChatSortMenu, type ThreadSortMenuProps } from "./Sidebar";
import { SidebarArchivedHubs, SidebarHubRow } from "./SidebarHubRow";
import { SidebarPrimaryAction } from "./SidebarPrimaryAction";
import {
  resolveGroupCoordinatorRowLabel,
  resolveGroupsListEmptyState,
} from "./SidebarGroupsSurface.logic";
import {
  useProjectAgentSummaries,
  useProjectAgentSummariesStore,
} from "./chat/project/useProjectAgentSummaries";
import { SidebarGroup, SidebarMenu } from "./ui/sidebar";
import { RenameDialog } from "./RenameDialog";
import { toastManager } from "./ui/toast";
import type { Project } from "../types";
// Rename fires once per project per session; the effect re-runs on every snapshot
// while the server has not yet echoed the new title. `inFlight` only dedupes the
// outstanding call — an id moves into the done set once the dispatch resolves, so a
// transient failure retries on the next snapshot instead of being swallowed.
const studioAdoptionDispatchedIds = new Set<string>();
const studioAdoptionInFlightIds = new Set<string>();

// Browser tests remount the surface inside one test and must start from a clean
// slate — the module-level set otherwise leaks "already dispatched" across mounts.
export function resetStudioAdoptionDispatchedIdsForTests(): void {
  studioAdoptionDispatchedIds.clear();
  studioAdoptionInFlightIds.clear();
}

export function SidebarGroupsSurface({
  groupProjects,
  projectSidebarDataById,
  threadsHydrated,
  visualActiveThreadId,
  threadSortMenuProps,
  renderThreadRow,
  renderListSectionHeader,
  renderPinnedThreadsSection,
  onOpenThread,
  onOpenGroupSettings,
  onProjectContextMenu,
}: {
  readonly groupProjects: readonly Project[];
  readonly projectSidebarDataById: ReadonlyMap<ProjectId, SidebarDerivedProjectData>;
  readonly threadsHydrated: boolean;
  readonly visualActiveThreadId: ThreadId | null;
  readonly threadSortMenuProps: ThreadSortMenuProps;
  readonly renderThreadRow: (
    thread: SidebarThreadSummary,
    orderedProjectThreadIds: readonly ThreadId[],
    topLevel?: boolean,
    projectContextLabel?: string,
  ) => ReactNode;
  readonly renderListSectionHeader: (label: string, toolbar: ReactNode) => ReactNode;
  readonly renderPinnedThreadsSection: () => ReactNode;
  readonly onOpenThread: (threadId: ThreadId) => void;
  readonly onOpenGroupSettings: (
    projectId: ProjectId,
    mode: "onboarding" | "edit",
    options?: { readonly discardable?: boolean },
  ) => void;
  readonly onProjectContextMenu: (projectId: ProjectId, position: { x: number; y: number }) => void;
}) {
  const homeDir = useWorkspacePathsStore((store) => store.homeDir);
  const chatWorkspaceRoot = useWorkspacePathsStore((store) => store.chatWorkspaceRoot);
  const studioWorkspaceRoot = useWorkspacePathsStore((store) => store.studioWorkspaceRoot);
  const groupsWorkspaceRoot = useWorkspacePathsStore((store) => store.groupsWorkspaceRoot);
  const toggleProject = useStore((store) => store.toggleProject);
  const projects = useStore((store) => store.projects);
  const sidebarThreadSummaryById = useStore((store) => store.sidebarThreadSummaryById);
  const { summariesByProjectId } = useProjectAgentSummaries();
  const projectLabelById = useMemo(() => {
    const map = new Map<ProjectId, string>();
    for (const project of projects) {
      map.set(project.id, resolveSidebarProjectRowLabel(project));
    }
    return map;
  }, [projects]);
  const groupNeedsAttention = useHubsNeedingAttention(groupProjects, summariesByProjectId);
  const pinnedProjectAgentIds = usePinnedProjectAgentsStore((store) => store.pinnedProjectAgentIds);
  const pinnedProjectAgentIdSet = new Set(pinnedProjectAgentIds);
  const toggleProjectAgentPinned = usePinnedProjectAgentsStore(
    (store) => store.toggleProjectAgentPinned,
  );
  const [newGroupDialogOpen, setNewGroupDialogOpen] = useState(false);

  const activeGroups = groupProjects.filter(
    (project) => summariesByProjectId.get(project.id)?.archivedAt == null,
  );
  const archivedGroups = groupProjects.filter(
    (project) => summariesByProjectId.get(project.id)?.archivedAt != null,
  );

  const unarchiveGroup = async (projectId: ProjectId) => {
    const api = readLocalNativeApi();
    if (!api?.projectAgent) return;
    const overview = await api.projectAgent
      .unarchiveGroup({ requestId: crypto.randomUUID(), projectId })
      .catch(() => null);
    if (overview) {
      useProjectAgentSummariesStore.getState().applyOverview(overview);
    }
  };

  // Adopt the legacy Studio container in place: retitle it "Hubs" once so its
  // existing chats stay under it. Idempotent — the row stops matching once renamed.
  // threadsHydrated doubles as the connected-api signal: the hydrated snapshot only
  // lands after the API negotiated, so gating on it retries adoption once the
  // transport is live instead of silently returning on a null api.
  useEffect(() => {
    if (!threadsHydrated) {
      return;
    }
    const legacy = findLegacyStudioContainerForAdoption(groupProjects, {
      homeDir,
      chatWorkspaceRoot,
      studioWorkspaceRoot,
      groupsWorkspaceRoot,
    });
    if (
      !legacy ||
      studioAdoptionDispatchedIds.has(legacy.id) ||
      studioAdoptionInFlightIds.has(legacy.id)
    ) {
      return;
    }
    const api = readLocalNativeApi();
    if (!api) {
      return;
    }
    studioAdoptionInFlightIds.add(legacy.id);
    void api.orchestration
      .dispatchCommand({
        type: "project.meta.update",
        commandId: newCommandId(),
        projectId: legacy.id,
        title: "Hubs",
      })
      .then(() => {
        studioAdoptionDispatchedIds.add(legacy.id);
      })
      .catch(() => {
        // Leave unmarked: a transient failure retries on the next snapshot.
      })
      .finally(() => {
        studioAdoptionInFlightIds.delete(legacy.id);
      });
  }, [
    chatWorkspaceRoot,
    groupProjects,
    groupsWorkspaceRoot,
    homeDir,
    studioWorkspaceRoot,
    threadsHydrated,
  ]);

  const createGroup = async (title: string) => {
    const trimmed = title.trim();
    if (trimmed.length === 0) {
      return;
    }
    let projectId: ProjectId | null = null;
    try {
      projectId = await createGroupProject({ title: trimmed });
    } catch (error) {
      toastManager.add({
        type: "error",
        title: "Unable to create hub",
        description: error instanceof Error ? error.message : "An error occurred.",
      });
      // Re-throw so the dialog stays open for a retry instead of closing silently.
      throw error;
    }
    if (!projectId) {
      toastManager.add({
        type: "error",
        title: "Unable to create hub",
        description: "The Hubs workspace is not ready yet — try again in a moment.",
      });
      throw new Error("Hub creation is not ready yet.");
    }
    // This dialog opening just created the group — Cancel may offer discard.
    onOpenGroupSettings(projectId, "onboarding", { discardable: true });
  };

  const emptyState = resolveGroupsListEmptyState({
    threadsHydrated,
    groupCount: groupProjects.length,
  });

  return (
    <>
      <SidebarGroup className="px-1.5 pt-1 pb-1.5">
        <SidebarMenu className="gap-0.5">
          <SidebarPrimaryAction
            icon={NewThreadIcon}
            iconClassName="size-3.5"
            label="New hub"
            // The /hubs route gates on the same root: without it
            // createGroupProject can only fail, so hold the action off.
            disabled={!groupsWorkspaceRoot}
            onClick={() => {
              setNewGroupDialogOpen(true);
            }}
          />
        </SidebarMenu>
      </SidebarGroup>
      <SidebarGroup className="px-1.5 py-1.5">
        {renderPinnedThreadsSection()}
        {renderListSectionHeader("Hubs", <ChatSortMenu {...threadSortMenuProps} />)}
        <SidebarMenu className="gap-3">
          {activeGroups.length > 0 ? (
            activeGroups.map((project) => {
              const projectSidebarData = projectSidebarDataById.get(project.id);
              const coordinatorSummary = summariesByProjectId.get(project.id) ?? null;
              const coordinatorRowLabel = resolveGroupCoordinatorRowLabel({
                configured: coordinatorSummary?.configured === true,
                coordinatorName: coordinatorSummary?.coordinatorName,
                groupName: resolveSidebarProjectRowLabel(project),
                remoteName: project.remoteName,
                threadTitle:
                  coordinatorSummary?.coordinatorThreadId != null
                    ? sidebarThreadSummaryById[coordinatorSummary.coordinatorThreadId]?.title
                    : null,
              });
              const orderedThreadIds = projectSidebarData?.orderedProjectThreadIds ?? [];
              return (
                <SidebarHubRow
                  key={project.id}
                  hubLabel={resolveSidebarProjectRowLabel(project)}
                  coordinatorLabel={coordinatorRowLabel}
                  summary={coordinatorSummary}
                  active={
                    coordinatorSummary?.configured === true &&
                    coordinatorSummary.coordinatorThreadId === visualActiveThreadId
                  }
                  needsAttention={groupNeedsAttention.has(project.id)}
                  hasThreads={(projectSidebarData?.allProjectThreadCount ?? 0) > 0}
                  expanded={project.expanded}
                  pin={{
                    pinned: pinnedProjectAgentIdSet.has(project.id),
                    onToggle: () => toggleProjectAgentPinned(project.id),
                  }}
                  onToggleExpanded={() => toggleProject(project.id)}
                  onOpenCoordinator={onOpenThread}
                  onOpenSettings={(mode) => onOpenGroupSettings(project.id, mode)}
                  onContextMenu={(position) => onProjectContextMenu(project.id, position)}
                >
                  {(projectSidebarData?.visibleEntries ?? []).map((entry) =>
                    renderThreadRow(
                      entry.thread,
                      orderedThreadIds,
                      false,
                      entry.thread.projectId !== project.id
                        ? (projectLabelById.get(entry.thread.projectId) ?? undefined)
                        : undefined,
                    ),
                  )}
                </SidebarHubRow>
              );
            })
          ) : (
            <div className="px-2 pt-4 text-center text-ui text-muted-foreground/58">
              {emptyState === "loading" ? "Loading hubs…" : "No hubs yet"}
            </div>
          )}
        </SidebarMenu>
        <SidebarArchivedHubs
          hubs={archivedGroups.map((project) => ({
            id: project.id,
            label: resolveSidebarProjectRowLabel(project),
            coordinatorIcon: summariesByProjectId.get(project.id)?.coordinatorIcon,
          }))}
          onContextMenu={onProjectContextMenu}
          onUnarchive={(projectId) => void unarchiveGroup(projectId)}
        />
      </SidebarGroup>
      <RenameDialog
        open={newGroupDialogOpen}
        title="New hub"
        description="Create a hub container for coordinated work."
        initialValue=""
        placeholder="Hub name"
        saveLabel="Create hub"
        onOpenChange={setNewGroupDialogOpen}
        onSave={createGroup}
      />
    </>
  );
}
