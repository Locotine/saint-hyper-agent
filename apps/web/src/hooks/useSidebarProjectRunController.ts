// FILE: useSidebarProjectRunController.ts
// Purpose: Owns Sidebar project-run discovery, server attribution, dialog state, and lifecycle actions.
// Layer: Web Sidebar controller hook
// Exports: useSidebarProjectRunController

import { type ProjectId, type ServerLocalServerProcess } from "@saint/contracts";
import { LOCAL_HOST_ID, type HostId } from "@saint/shared/hostId";
import { localServerAddressLabel, localServerMatchesRun } from "@saint/shared/localServers";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { findDeepestWorkspaceRootMatch } from "../components/Sidebar.logic";
import { toastManager } from "../components/ui/toast";
import { apiFor } from "../hosts/hostApi";
import { isHomeChatContainerProject } from "../lib/chatProjects";
import { projectDiscoverScriptsQueryOptions, withHostKey } from "../lib/projectReactQuery";
import { forwardRemoteHostUrl } from "../lib/remoteServerForward";
import { serverQueryKeys, sidebarLocalServersQueryOptions } from "../lib/serverReactQuery";
import { newCommandId } from "../lib/utils";
import { readLocalNativeApi } from "../nativeApi";
import { projectRunsOfHost, useProjectRunStore, type ProjectRunState } from "../projectRunStore";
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
  /** The SSH host the projects are on, with its alias; this computer when omitted. */
  readonly remote?: { readonly hostId: HostId; readonly alias: string } | undefined;
}) {
  const hostId = input.remote?.hostId ?? LOCAL_HOST_ID;
  const remoteAlias = input.remote?.alias ?? null;
  const queryClient = useQueryClient();
  const runsOfAllHosts = useProjectRunStore((state) => state.runsByProjectId);
  const projectRunsByProjectId = useMemo(
    () => projectRunsOfHost(runsOfAllHosts, hostId),
    [hostId, runsOfAllHosts],
  );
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
      hostId,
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
      hostId,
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

  const invalidateLocalServers = useCallback(
    () =>
      void queryClient.invalidateQueries({
        queryKey: withHostKey(serverQueryKeys.localServers(), hostId),
      }),
    [hostId, queryClient],
  );

  const startProjectRun = useCallback(
    async (projectId: ProjectId, command: string, cwd: string) => {
      const api = apiFor(hostId);
      const project = input.projectById.get(projectId);
      if (!project || projectRunsByProjectId[projectId]) {
        return;
      }
      if (!api) {
        if (hostId !== LOCAL_HOST_ID) {
          toastManager.add({
            type: "error",
            title: `Failed to run "${project.name}"`,
            description: "This host is not connected.",
          });
        }
        return;
      }
      const env = projectScriptRuntimeEnv({
        project: { cwd: project.cwd },
        worktreePath: null,
      });

      storeUpsertProjectRun(
        {
          projectId,
          command,
          cwd,
          pid: null,
          startedAt: new Date().toISOString(),
          status: "starting",
        },
        hostId,
      );
      try {
        const { server } = await api.projects.runDevServer({
          projectId,
          command,
          cwd,
          env,
        });
        storeUpsertProjectRun(server, hostId);
        invalidateLocalServers();
      } catch (error) {
        storeRemoveProjectRun(projectId, hostId);
        toastManager.add({
          type: "error",
          title: `Failed to run "${project.name}"`,
          description: error instanceof Error ? error.message : "Unable to start the run command.",
        });
      }
    },
    [
      hostId,
      input.projectById,
      invalidateLocalServers,
      projectRunsByProjectId,
      storeRemoveProjectRun,
      storeUpsertProjectRun,
    ],
  );

  const stopProjectRun = useCallback(
    async (projectId: ProjectId) => {
      const api = apiFor(hostId);
      if (!api) {
        storeRemoveProjectRun(projectId, hostId);
        return;
      }
      storeRemoveProjectRun(projectId, hostId);
      try {
        await api.projects.stopDevServer({ projectId });
      } catch (error) {
        try {
          const { servers } = await api.projects.listDevServers();
          useProjectRunStore.getState().replaceAll(servers, hostId);
        } catch {
          // The dev-server event stream remains the final reconciliation path.
        }
        toastManager.add({
          type: "error",
          title: "Failed to stop run",
          description: error instanceof Error ? error.message : "Unable to stop the dev server.",
        });
      } finally {
        invalidateLocalServers();
      }
    },
    [hostId, invalidateLocalServers, storeRemoveProjectRun],
  );

  const openProjectRunServer = useCallback(
    async (projectId: ProjectId) => {
      // The page opens in this computer's browser, whichever host serves it.
      const api = readLocalNativeApi();
      const server = serverByProjectIdRef.current.get(projectId);
      const url = server ? firstLocalServerUrl(server) : null;
      if (!api || !server || !url) return;
      try {
        await api.shell.openExternal(
          hostId === LOCAL_HOST_ID ? url : await forwardRemoteHostUrl(url, remoteAlias),
        );
      } catch (error) {
        toastManager.add({
          type: "error",
          title: `Unable to open ${localServerAddressLabel(server)}`,
          description: error instanceof Error ? error.message : "Unable to open the local server.",
        });
      }
    },
    [hostId, remoteAlias],
  );

  const persistProjectRunCommand = useCallback(
    async (projectId: ProjectId, command: string) => {
      const api = apiFor(hostId);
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
    [hostId, input.projectById],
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
