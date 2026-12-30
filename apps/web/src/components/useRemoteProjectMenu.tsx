// FILE: useRemoteProjectMenu.tsx
// Purpose: What the right-click menu of a connected host's project or hub does (pin, edit, move the
//          folder, dev server, threads, remove), with the menu and the dialogs it opens.
// Layer: Sidebar UI
// Exports: useRemoteProjectMenu, RemoteProjectMenuState

import { MAX_PINNED_PROJECTS, ProjectId, type ThreadId } from "@saint/contracts";
import { scopeProject, type HostId } from "@saint/shared/hostId";
import { pluralize } from "@saint/shared/text";
import { useState, type ReactNode } from "react";

import { toastManager } from "~/components/ui/toast";
import { useCopyPathToClipboard } from "~/hooks/useCopyToClipboard";
import { useRemoveHostThreads } from "~/hooks/useRemoveHostThreads";
import {
  firstLocalServerUrl,
  type useSidebarProjectRunController,
} from "~/hooks/useSidebarProjectRunController";
import { hostHandle } from "~/hosts/hostScope";
import {
  removeHostProject,
  renameHostProject,
  setHostProjectPinned,
} from "~/hosts/hostThreadCreate";
import { pinActionLabel } from "~/lib/pin";
import type { RemoteCatalogProject } from "~/lib/remoteHostCatalog";
import { readLocalNativeApi } from "~/nativeApi";
import { usePinnedProjectsStore } from "~/pinnedProjectsStore";
import { useStore } from "~/store";
import { EditProjectDialog, type EditProjectValue } from "./EditProjectDialog";
import { ProjectContextMenu, type ProjectContextMenuId } from "./ProjectContextMenu";
import { RelocateProjectDialog } from "./RelocateProjectDialog";

export type RemoteProjectMenuState = { x: number; y: number } | null;

/** Confirms, then removes a project from its host's Saint; the folder on the host is kept. */
async function confirmRemoveHostProject(input: {
  hostId: HostId;
  host: string;
  projectId: string;
  title: string;
  threadCount: number;
}) {
  const api = readLocalNativeApi();
  if (!api) return;
  const confirmed = await api.dialogs.confirm(
    [
      `Remove project "${input.title}" from ${input.host}?`,
      input.threadCount > 0
        ? `This deletes its ${input.threadCount} ${input.threadCount === 1 ? "thread" : "threads"} in Saint. The folder on ${input.host} is not touched.`
        : `The folder on ${input.host} is not touched.`,
    ].join("\n"),
  );
  if (!confirmed) return;
  try {
    await removeHostProject(input.hostId, ProjectId.makeUnsafe(input.projectId));
  } catch (error) {
    toastManager.add({
      type: "error",
      title: `Could not remove the project on ${input.host}`,
      description: error instanceof Error ? error.message : String(error),
    });
  }
}

/** Confirms, then archives or deletes every listed thread of a host's project. */
async function confirmHostProjectThreads(input: {
  action: "archive" | "delete";
  hostId: HostId;
  title: string;
  threadIds: readonly ThreadId[];
  removeHostThreads: ReturnType<typeof useRemoveHostThreads>;
}) {
  const { action, hostId, title, threadIds, removeHostThreads } = input;
  const api = readLocalNativeApi();
  if (!api) return;
  const threads = `${threadIds.length} ${pluralize(threadIds.length, "thread")}`;
  const confirmed = await api.dialogs.confirm(
    action === "archive"
      ? [
          `Archive ${threads} in "${title}"?`,
          "Archived threads are hidden from the sidebar but can be restored later.",
        ].join("\n")
      : [
          `Delete ${threads} in "${title}"?`,
          "This permanently clears conversation history for these threads.",
        ].join("\n"),
  );
  if (!confirmed) return;
  const failureCount = (await removeHostThreads(action, hostId, threadIds)).length;
  const doneCount = threadIds.length - failureCount;
  const failed = `Failed to ${action} ${failureCount} ${pluralize(failureCount, "thread")}.`;
  if (doneCount === 0) {
    toastManager.add({ type: "error", title: `Failed to ${action} threads`, description: failed });
    return;
  }
  const verb = action === "archive" ? "archived" : "deleted";
  toastManager.add({
    type: failureCount > 0 ? "warning" : "success",
    title:
      doneCount === 1
        ? `Thread ${verb}`
        : `${action === "archive" ? "Archived" : "Deleted"} ${doneCount} threads`,
    description: failureCount > 0 ? failed : `"${title}" cleared.`,
  });
}

/** Call inside the host's `HostScope`. */
export function useRemoteProjectMenu(input: {
  hostId: HostId;
  host: string;
  project: Omit<RemoteCatalogProject, "threads">;
  /** The threads the menu's archive and delete rows act on. */
  threadIds: readonly ThreadId[];
  projectRuns: ReturnType<typeof useSidebarProjectRunController>;
  menuPosition: RemoteProjectMenuState;
  onMenuPositionChange: (position: RemoteProjectMenuState) => void;
  moveToSpace?: ReactNode;
  coordinator?: ReactNode;
}) {
  const { hostId, host, project, threadIds, projectRuns, menuPosition } = input;
  const setMenuPosition = input.onMenuPositionChange;
  const projectId = ProjectId.makeUnsafe(project.id);
  const scopedProjectId = scopeProject(hostId, projectId);
  const removeHostThreads = useRemoveHostThreads();
  const copyPathToClipboard = useCopyPathToClipboard();
  const [dialog, setDialog] = useState<"edit" | "relocate" | null>(null);
  const hasProjectRun = Boolean(projectRuns.projectRunsByProjectId[projectId]);
  const devServer = projectRuns.projectRunServerByProjectId.get(projectId) ?? null;
  // Pinned here, or on the host itself; both the store and the host's flag are reactive.
  const pinnedHere = usePinnedProjectsStore((store) =>
    store.pinnedProjectIds.includes(scopedProjectId),
  );
  const isPinned = pinnedHere || project.isPinned;
  const stored = useStore((store) => store.projects.find((entry) => entry.id === projectId));
  const threadCount = useStore(
    (store) =>
      Object.values(store.sidebarThreadSummaryById).filter(
        (thread) => thread.projectId === projectId,
      ).length,
  );
  const appearance = stored?.appearance ?? null;
  const folderName = stored?.folderName ?? project.title;

  const fail = (title: string, error: unknown) =>
    toastManager.add({
      type: "error",
      title,
      description: error instanceof Error ? error.message : String(error),
    });
  const togglePin = async () => {
    const pins = usePinnedProjectsStore.getState();
    if (isPinned) pins.unpinProject(scopedProjectId);
    else if (!pins.pinProject(scopedProjectId)) {
      toastManager.add({
        type: "warning",
        title: "Project pin limit reached",
        description: `You can pin up to ${MAX_PINNED_PROJECTS} projects.`,
      });
      return;
    }
    try {
      await setHostProjectPinned(hostId, projectId, !isPinned);
    } catch (error) {
      if (isPinned) pins.pinProject(scopedProjectId);
      else pins.unpinProject(scopedProjectId);
      fail(`Could not ${isPinned ? "unpin" : "pin"} the project on ${host}`, error);
    }
  };
  const removeProject = () =>
    void confirmRemoveHostProject({
      hostId,
      host,
      projectId: project.id,
      title: project.title,
      threadCount,
    });
  const onAction = (id: ProjectContextMenuId) => {
    setMenuPosition(null);
    if (id === "copy-path") copyPathToClipboard(project.workspaceRoot);
    else if (id === "start-dev") projectRuns.openProjectRunDialog(projectId);
    else if (id === "stop-dev") void projectRuns.handleStopProjectRun(projectId);
    else if (id === "open-dev-server") void projectRuns.handleOpenProjectRunServer(projectId);
    else if (id === "rename") setDialog("edit");
    else if (id === "relocate") setDialog("relocate");
    else if (id === "toggle-pin") void togglePin();
    else if (id === "archive-threads" || id === "delete-threads") {
      void confirmHostProjectThreads({
        action: id === "archive-threads" ? "archive" : "delete",
        hostId,
        title: project.title,
        threadIds,
        removeHostThreads,
      });
    } else if (id === "delete") removeProject();
  };
  const saveProject = async (next: EditProjectValue) => {
    hostHandle(hostId).store.getState().setProjectAppearanceLocally(projectId, next.appearance);
    // The name is the host's own title; clearing it gives the folder's name back.
    const title = next.name.trim() || folderName;
    if (title === project.title) return;
    try {
      await renameHostProject(hostId, projectId, title);
    } catch (error) {
      fail(`Could not rename the project on ${host}`, error);
    }
  };

  const menu = (
    <>
      {menuPosition ? (
        <ProjectContextMenu
          position={menuPosition}
          onClose={() => setMenuPosition(null)}
          onAction={onAction}
          pinLabel={pinActionLabel("project", isPinned)}
          hasThreads={threadIds.length > 0}
          devServer={{
            isRunning: hasProjectRun,
            hasOpenServer: devServer !== null && firstLocalServerUrl(devServer) !== null,
          }}
          moveToSpace={input.moveToSpace}
          coordinator={input.coordinator}
        />
      ) : null}
      {dialog === "edit" ? (
        <EditProjectDialog
          open
          cwd={project.workspaceRoot}
          folderName={folderName}
          initialValue={{
            name: project.title === folderName ? "" : project.title,
            appearance,
          }}
          onOpenChange={(open) => {
            if (!open) setDialog(null);
          }}
          onSave={(next) => void saveProject(next)}
        />
      ) : null}
      {dialog === "relocate" ? (
        <RelocateProjectDialog
          projectId={projectId}
          hostId={hostId}
          workspaceRoot={project.workspaceRoot}
          onOpenChange={(open) => {
            if (!open) setDialog(null);
          }}
        />
      ) : null}
    </>
  );
  return {
    menu,
    appearance,
    isPinned,
    isRunning: hasProjectRun || devServer !== null,
    togglePin: () => void togglePin(),
    editProject: () => setDialog("edit"),
    removeProject,
  };
}
