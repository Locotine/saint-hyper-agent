// FILE: useSidebarProjectRunController.ts
// Purpose: Owns Sidebar project-run discovery, server attribution, dialog state, and lifecycle actions.
// Layer: Web Sidebar controller hook
// Exports: useSidebarProjectRunController

import { type ProjectId, type ServerLocalServerProcess } from "@saint/contracts";
import { localServerAddressLabel, localServerMatchesRun } from "@saint/shared/localServers";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { findDeepestWorkspaceRootMatch } from "../components/Sidebar.logic";
import { toastManager } from "../components/ui/toast";
import { isHomeChatContainerProject } from "../lib/chatProjects";
import { projectDiscoverScriptsQueryOptions } from "../lib/projectReactQuery";
import { serverQueryKeys, sidebarLocalServersQueryOptions } from "../lib/serverReactQuery";
import { newCommandId } from "../lib/utils";
import { readLocalNativeApi } from "../nativeApi";
import { useProjectRunStore, type ProjectRunState } from "../projectRunStore";
import {
  selectPrimaryProjectRunCommand,
  upsertProjectRunCommandScripts,
} from "../projectRunTargets";
import { projectScriptRuntimeEnv } from "../projectScripts";
import type { Project } from "../types";

export function firstLocalServerUrl(server: ServerLocalServerProcess): string | null {
  return server.addresses.find((address) => address.url)?.url ?? null;
}

function findTrackedProjectRunServer(
  run: ProjectRunState | null | undefined,
  servers: readonly ServerLocalServerProcess[],
): ServerLocalServerProcess | null {
  if (!run) {
    return null;
  }
  return servers.find((server) => localServerMatchesRun(server, run)) ?? null;
}

export function useSidebarProjectRunController(input: {
  readonly projects: readonly Project[];
  readonly projectById: ReadonlyMap<ProjectId, Project>;
  readonly homeDir: string | null;
  readonly chatWorkspaceRoot: string | null;
  /** Project whose context menu is open: its scripts load early, so the dialog opens filled in. */
  readonly menuProjectId?: ProjectId | null;
}) {
  const queryClient = useQueryClient();
  const projectRunsByProjectId = useProjectRunStore((state) => state.runsByProjectId);
  const storeUpsertProjectRun = useProjectRunStore((state) => state.upsertRun);
  const storeRemoveProjectRun = useProjectRunStore((state) => state.removeRun);
  const [dialogProjectId, setDialogProjectId] = useState<ProjectId | null>(null);
  // The command as typed, with the directory it was meant for; null follows the project's default.
  const [edit, setEdit] = useState<{ command: string; cwd: string } | null>(null);

  const runnableProjects = useMemo(
    () =>
      input.projects.filter(
        (project) =>
          project.kind === "project" &&
          !isHomeChatContainerProject(project, {
            homeDir: input.homeDir,
            chatWorkspaceRoot: input.chatWorkspaceRoot,
          }),
      ),
    [input.chatWorkspaceRoot, input.homeDir, input.projects],
  );
  // Only the project whose menu or dialog is open is scanned for package scripts.
  const targetProjectId = dialogProjectId ?? input.menuProjectId ?? null;
  const targetProject = targetProjectId ? input.projectById.get(targetProjectId) : undefined;
  const discoveryEnabled =
    targetProject !== undefined &&
    runnableProjects.some((project) => project.id === targetProject.id) &&
    !targetProject.scripts.some((script) => !script.runOnWorktreeCreate);
  const discovery = useQuery(
    projectDiscoverScriptsQueryOptions({
      cwd: targetProject?.cwd ?? null,
      enabled: discoveryEnabled,
    }),
  );
  const runCommand = targetProject
    ? selectPrimaryProjectRunCommand({
        project: targetProject,
        // Placeholder data may still be the previous project's.
        discoveredTargets: discovery.isPlaceholderData ? [] : (discovery.data?.targets ?? []),
      })
    : null;
  const dialogCommandDraft = edit?.command ?? runCommand?.command ?? "";
  const commandCwd = edit?.cwd ?? runCommand?.cwd ?? targetProject?.cwd ?? null;
  const setDialogCommandDraft = useCallback(
    (command: string) => {
      if (commandCwd !== null) setEdit({ command, cwd: commandCwd });
    },
    [commandCwd],
  );

  const hasActiveProjectRun = useMemo(
    () => Object.keys(projectRunsByProjectId).length > 0,
    [projectRunsByProjectId],
  );
  const localServersQuery = useQuery(
    sidebarLocalServersQueryOptions({
      hasActiveProjectRun,
      hasProjects: runnableProjects.length > 0,
    }),
  );
  const serverByProjectId = useMemo(() => {
    const servers = localServersQuery.data?.servers ?? [];
    const serversByProject = new Map<ProjectId, ServerLocalServerProcess>();

    for (const run of Object.values(projectRunsByProjectId)) {
      const server = findTrackedProjectRunServer(run, servers);
      if (server) {
        serversByProject.set(run.projectId, server);
      }
    }
    for (const server of servers) {
      if (!server.cwd) continue;
      const project = findDeepestWorkspaceRootMatch(
        runnableProjects,
        server.cwd,
        (candidate) => candidate.cwd,
      );
      if (project && !serversByProject.has(project.id)) {
        serversByProject.set(project.id, server);
      }
    }
    return serversByProject;
  }, [localServersQuery.data?.servers, projectRunsByProjectId, runnableProjects]);
  const serverByProjectIdRef = useRef(serverByProjectId);
  useEffect(() => {
    serverByProjectIdRef.current = serverByProjectId;
  }, [serverByProjectId]);

  const startProjectRun = useCallback(
    async (projectId: ProjectId, command: string, cwd: string) => {
      const api = readLocalNativeApi();
      const project = input.projectById.get(projectId);
      if (!api || !project || projectRunsByProjectId[projectId]) {
        return;
      }
      const env = projectScriptRuntimeEnv({
        project: { cwd: project.cwd },
        worktreePath: null,
      });

      storeUpsertProjectRun({
        projectId,
        command,
        cwd,
        pid: null,
        startedAt: new Date().toISOString(),
        status: "starting",
      });
      try {
        const { server } = await api.projects.runDevServer({
          projectId,
          command,
          cwd,
          env,
        });
        storeUpsertProjectRun(server);
        void queryClient.invalidateQueries({ queryKey: serverQueryKeys.localServers() });
      } catch (error) {
        storeRemoveProjectRun(projectId);
        toastManager.add({
          type: "error",
          title: `Failed to run "${project.name}"`,
          description: error instanceof Error ? error.message : "Unable to start the run command.",
        });
      }
    },
    [
      input.projectById,
      projectRunsByProjectId,
      queryClient,
      storeRemoveProjectRun,
      storeUpsertProjectRun,
    ],
  );

  const stopProjectRun = useCallback(
    async (projectId: ProjectId) => {
      const api = readLocalNativeApi();
      if (!api) {
        storeRemoveProjectRun(projectId);
        return;
      }
      storeRemoveProjectRun(projectId);
      try {
        await api.projects.stopDevServer({ projectId });
      } catch (error) {
        try {
          const { servers } = await api.projects.listDevServers();
          useProjectRunStore.getState().replaceAll(servers);
        } catch {
          // The dev-server event stream remains the final reconciliation path.
        }
        toastManager.add({
          type: "error",
          title: "Failed to stop run",
          description: error instanceof Error ? error.message : "Unable to stop the dev server.",
        });
      } finally {
        void queryClient.invalidateQueries({ queryKey: serverQueryKeys.localServers() });
      }
    },
    [queryClient, storeRemoveProjectRun],
  );

  const openProjectRunServer = useCallback(async (projectId: ProjectId) => {
    const api = readLocalNativeApi();
    const server = serverByProjectIdRef.current.get(projectId);
    const url = server ? firstLocalServerUrl(server) : null;
    if (!api || !server || !url) return;
    try {
      await api.shell.openExternal(url);
    } catch (error) {
      toastManager.add({
        type: "error",
        title: `Unable to open ${localServerAddressLabel(server)}`,
        description: error instanceof Error ? error.message : "Unable to open the local server.",
      });
    }
  }, []);

  const persistProjectRunCommand = useCallback(
    async (projectId: ProjectId, command: string) => {
      const api = readLocalNativeApi();
      const project = input.projectById.get(projectId);
      if (!api || !project) return;
      const nextScripts = upsertProjectRunCommandScripts({ scripts: project.scripts, command });
      if (!nextScripts) return;
      try {
        await api.orchestration.dispatchCommand({
          type: "project.meta.update",
          commandId: newCommandId(),
          projectId,
          scripts: nextScripts,
        });
      } catch (error) {
        console.error("Failed to save project run command", { projectId, error });
      }
    },
    [input.projectById],
  );

  const openProjectRunDialog = useCallback((projectId: ProjectId) => {
    setEdit(null);
    setDialogProjectId(projectId);
  }, []);
  const closeProjectRunDialog = useCallback(() => {
    // Hold the shown command while the dialog plays its exit transition.
    setDialogCommandDraft(dialogCommandDraft);
    setDialogProjectId(null);
  }, [dialogCommandDraft, setDialogCommandDraft]);
  const confirmProjectRun = useCallback(() => {
    if (!dialogProjectId || commandCwd === null) return;
    const command = dialogCommandDraft.trim();
    if (!command) return;
    closeProjectRunDialog();
    void persistProjectRunCommand(dialogProjectId, command);
    void startProjectRun(dialogProjectId, command, commandCwd);
  }, [
    closeProjectRunDialog,
    commandCwd,
    dialogCommandDraft,
    dialogProjectId,
    persistProjectRunCommand,
    startProjectRun,
  ]);

  return {
    projectRunsByProjectId,
    projectRunServerByProjectId: serverByProjectId,
    projectRunDialogProjectId: dialogProjectId,
    projectRunDialogProject: dialogProjectId
      ? (input.projectById.get(dialogProjectId) ?? null)
      : null,
    projectRunDialogExistingRun: dialogProjectId
      ? (projectRunsByProjectId[dialogProjectId] ?? null)
      : null,
    projectRunDialogCommandDraft: dialogCommandDraft,
    setProjectRunDialogCommandDraft: setDialogCommandDraft,
    projectRunDialogCommandIsValid: dialogCommandDraft.trim().length > 0,
    /** The default command is still being looked up, so an empty field is not an error yet. */
    projectRunDialogCommandIsPending:
      edit === null && discoveryEnabled && discovery.isPlaceholderData,
    openProjectRunDialog,
    closeProjectRunDialog,
    handleConfirmProjectRun: confirmProjectRun,
    handleStopProjectRun: stopProjectRun,
    handleOpenProjectRunServer: openProjectRunServer,
  } as const;
}
