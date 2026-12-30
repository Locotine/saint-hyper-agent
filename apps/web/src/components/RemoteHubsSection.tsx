// FILE: RemoteHubsSection.tsx
// Purpose: The hubs of connected SSH hosts, listed under this computer's hubs with the same rows,
//          settings dialog and right-click menu, acting on the host.
// Layer: Sidebar UI (renders only while the remote SSH bridge reports hosts)
// Exports: RemoteHubsSection, useIsRemoteHubRoute

import type { DesktopRemoteSshState, ProjectId, ThreadId } from "@saint/contracts";
import {
  LOCAL_HOST_ID,
  parseScopedThreadId,
  scopeThread,
  sshHostId,
  unscopeThread,
  type HostId,
} from "@saint/shared/hostId";
import { useQuery } from "@tanstack/react-query";
import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
  type ReactNode,
} from "react";

import { useHubsNeedingAttention } from "~/hooks/useHubsNeedingAttention";
import { useRemoteCatalogSortOptions } from "~/hooks/useRemoteHostCatalog";
import { useSidebarProjectRunController } from "~/hooks/useSidebarProjectRunController";
import { HostScope, hostHandle } from "~/hosts/hostScope";
import { hostStores } from "~/hosts/hostStores";
import { createGroupProject } from "~/lib/groupProjects";
import { AddPlusIcon, BotIcon } from "~/lib/icons";
import {
  buildRemoteHubsFromState,
  isHostHubThread,
  type RemoteCatalogProject,
} from "~/lib/remoteHostCatalog";
import { serverConfigQueryOptions } from "~/lib/serverReactQuery";
import { cn } from "~/lib/utils";
import { useStore } from "~/store";
import type { Project } from "~/types";
import { GroupSettingsDialog } from "./chat/group/GroupSettingsDialog";
import {
  projectAgentSummariesFor,
  useProjectAgentSummaries,
} from "./chat/project/useProjectAgentSummaries";
import { ProjectRunDialog } from "./ProjectRunDialog";
import { useOpenHostThread } from "./remoteThreadNavigation";
import { RemoteThreadRow } from "./RemoteThreadRow";
import { RenameDialog } from "./RenameDialog";
import { remoteHostRows } from "./settings/remoteHostsSettingsModel";
import { resolveSidebarProjectRowLabel } from "./Sidebar.logic";
import {
  SIDEBAR_CONTEXT_MENU_ITEM_CLASS_NAME,
  SidebarContextMenuIcon,
} from "./sidebarContextMenuStyles";
import {
  activateThreadWhenHydrated,
  resolveGroupCoordinatorRowLabel,
  resolveGroupsListEmptyState,
} from "./SidebarGroupsSurface.logic";
import { SidebarArchivedHubs, SidebarHubRow } from "./SidebarHubRow";
import { SidebarIconButton } from "./SidebarIconButton";
import { MenuItem } from "./ui/menu";
import { SidebarGroup, SidebarMenu } from "./ui/sidebar";
import { toastManager } from "./ui/toast";
import { useRemoteCollapsed } from "./useRemoteCollapsed";
import { useRemoteProjectMenu, type RemoteProjectMenuState } from "./useRemoteProjectMenu";

const NO_PROJECTS: readonly Project[] = [];

function isRemoteHubRoute(routeThreadParam: string | null): boolean {
  const scoped = routeThreadParam === null ? null : parseScopedThreadId(routeThreadParam);
  if (scoped === null) return false;
  const { hostId, threadId } = unscopeThread(scoped);
  const state = hostId === LOCAL_HOST_ID ? undefined : hostStores.peek(hostId)?.getState();
  if (!state) return false;
  const summaries = projectAgentSummariesFor(hostId).store.getState().summariesByProjectId;
  return isHostHubThread(state, summaries, threadId);
}

/** True while the open chat belongs to a connected host's hub, so the sidebar stays on Hubs. */
export function useIsRemoteHubRoute(routeThreadParam: string | null): boolean {
  const subscribe = useCallback(
    (listener: () => void) => {
      const scoped = routeThreadParam === null ? null : parseScopedThreadId(routeThreadParam);
      const stopStores = hostStores.subscribe(listener);
      const stopSummaries = scoped
        ? projectAgentSummariesFor(unscopeThread(scoped).hostId).store.subscribe(listener)
        : () => {};
      return () => {
        stopStores();
        stopSummaries();
      };
    },
    [routeThreadParam],
  );
  return useSyncExternalStore(subscribe, () => isRemoteHubRoute(routeThreadParam));
}

/** One section per host, below this computer's hubs. */
export function RemoteHubsSection(props: {
  state: DesktopRemoteSshState;
  activeThreadParam: string | null;
  renderListSectionHeader: (label: string, toolbar: ReactNode) => ReactNode;
}) {
  const collapsed = useRemoteCollapsed();
  return remoteHostRows(props.state).map((row) => {
    const hostKey =
      row.state?.hostKey ??
      props.state.savedHosts.find((saved) => saved.host === row.host)?.hostKey ??
      null;
    if (!hostKey) return null;
    const hostId = sshHostId(hostKey);
    return (
      <HostScope key={row.host} hostId={hostId}>
        <RemoteHostHubs
          hostId={hostId}
          host={row.host}
          collapsed={collapsed}
          activeThreadParam={props.activeThreadParam}
          renderListSectionHeader={props.renderListSectionHeader}
        />
      </HostScope>
    );
  });
}

function RemoteHostHubs(props: {
  hostId: HostId;
  host: string;
  collapsed: ReturnType<typeof useRemoteCollapsed>;
  activeThreadParam: string | null;
  renderListSectionHeader: (label: string, toolbar: ReactNode) => ReactNode;
}) {
  const { hostId, host, collapsed, activeThreadParam } = props;
  const live = useSyncExternalStore(
    hostStores.subscribe,
    () => hostStores.status(hostId).status === "live",
  );
  const { summariesByProjectId, loaded, applyOverview } = useProjectAgentSummaries();
  const projects = useStore((store) => store.projects);
  const sidebarThreadSummaryById = useStore((store) => store.sidebarThreadSummaryById);
  // Which chat is a hub's coordinator is known only from the summaries.
  const hydrated = useStore((store) => store.threadsHydrated) && (loaded || !live);
  const sortOptions = useRemoteCatalogSortOptions(hostId);
  const hubs = buildRemoteHubsFromState(
    { projects, sidebarThreadSummaryById },
    summariesByProjectId,
    sortOptions,
  );
  const projectById = useMemo(
    () => new Map(projects.map((project) => [project.id, project] as const)),
    [projects],
  );
  const hubProjects = useMemo(
    () => projects.filter((project) => project.kind === "group" || project.kind === "studio"),
    [projects],
  );
  const needsAttention = useHubsNeedingAttention(hubProjects, summariesByProjectId);
  const openHostThread = useOpenHostThread();
  const serverConfigQuery = useQuery({ ...serverConfigQueryOptions(hostId), enabled: live });
  const groupsWorkspaceRoot = serverConfigQuery.data?.groupsWorkspaceRoot ?? null;

  const [newHubOpen, setNewHubOpen] = useState(false);
  const [settings, setSettings] = useState<{
    projectId: ProjectId;
    mode: "onboarding" | "edit";
    discardable?: boolean;
  } | null>(null);
  const [menu, setMenu] = useState<{
    projectId: ProjectId;
    position: RemoteProjectMenuState;
  } | null>(null);
  const projectRuns = useSidebarProjectRunController({
    projects: live ? hubProjects : NO_PROJECTS,
    projectById,
    homeDir: null,
    chatWorkspaceRoot: null,
    menuProjectId: menu?.position ? menu.projectId : null,
    remote: { hostId, alias: host },
  });

  // A new coordinator opens once its row arrives, unless another chat was opened meanwhile.
  const activeThreadParamRef = useRef(activeThreadParam);
  useEffect(() => {
    activeThreadParamRef.current = activeThreadParam;
  }, [activeThreadParam]);
  const openCoordinatorWhenReady = (threadId: ThreadId) => {
    const openedFrom = activeThreadParamRef.current;
    const { store } = hostHandle(hostId);
    activateThreadWhenHydrated({
      hasThread: () => store.getState().sidebarThreadSummaryById[threadId] !== undefined,
      subscribe: (listener) => store.subscribe(listener),
      activate: () => {
        if (activeThreadParamRef.current === openedFrom) {
          openHostThread(scopeThread(hostId, threadId));
        }
      },
    });
  };

  const openSettings = (projectId: ProjectId, mode: "onboarding" | "edit", discardable = false) => {
    if (!live) {
      toastManager.add({ type: "error", title: `${host} is not connected.` });
      return;
    }
    setSettings({ projectId, mode, discardable });
  };
  const createHub = async (title: string) => {
    const trimmed = title.trim();
    if (trimmed.length === 0) return;
    try {
      const projectId = await createGroupProject({
        title: trimmed,
        on: { host: hostHandle(hostId), groupsWorkspaceRoot },
      });
      if (!projectId) {
        throw new Error(`The Hubs workspace on ${host} is not ready yet. Try again in a moment.`);
      }
      openSettings(projectId, "onboarding", true);
    } catch (error) {
      toastManager.add({
        type: "error",
        title: `Unable to create hub on ${host}`,
        description: error instanceof Error ? error.message : "An error occurred.",
      });
      // Keeps the dialog open for a retry.
      throw error;
    }
  };
  const unarchive = async (projectId: ProjectId) => {
    try {
      applyOverview(
        await hostHandle(hostId)
          .requireApi()
          .projectAgent.unarchiveGroup({ requestId: crypto.randomUUID(), projectId }),
      );
    } catch (error) {
      toastManager.add({
        type: "error",
        title: `Unable to unarchive the hub on ${host}`,
        description: error instanceof Error ? error.message : "An error occurred.",
      });
    }
  };
  const openMenu = (projectId: ProjectId, position: { x: number; y: number }) => {
    if (live) setMenu({ projectId, position });
  };

  if (!live && hubs.length === 0) return null;
  const isArchived = (hub: RemoteCatalogProject) =>
    summariesByProjectId.get(hub.id as ProjectId)?.archivedAt != null;
  const activeHubs = hubs.filter((hub) => !isArchived(hub));
  const settingsProject = settings ? projectById.get(settings.projectId) : undefined;
  const menuHub = menu ? hubs.find((hub) => hub.id === menu.projectId) : undefined;
  return (
    <SidebarGroup className={cn("px-1.5 py-1.5", !live && "opacity-60")}>
      {props.renderListSectionHeader(
        host,
        live ? (
          <SidebarIconButton
            icon={AddPlusIcon}
            label={`New hub on ${host}`}
            tooltip={`New hub on ${host}`}
            tooltipSide="top"
            disabled={groupsWorkspaceRoot === null}
            onClick={() => setNewHubOpen(true)}
          />
        ) : null,
      )}
      <SidebarMenu className="gap-3">
        {hydrated && activeHubs.length > 0 ? (
          activeHubs.map((hub) => {
            const projectId = hub.id as ProjectId;
            const project = projectById.get(projectId);
            const summary = summariesByProjectId.get(projectId) ?? null;
            const hubLabel = project ? resolveSidebarProjectRowLabel(project) : hub.title;
            const coordinatorThreadId = summary?.coordinatorThreadId ?? null;
            const collapseKey = `hub:${hostId}:${hub.id}`;
            const orderedThreadIds = hub.threads.map((thread) => thread.id as ThreadId);
            return (
              <SidebarHubRow
                key={hub.id}
                hubLabel={hubLabel}
                coordinatorLabel={resolveGroupCoordinatorRowLabel({
                  configured: summary?.configured === true,
                  coordinatorName: summary?.coordinatorName,
                  groupName: hubLabel,
                  remoteName: project?.remoteName,
                  threadTitle: coordinatorThreadId
                    ? sidebarThreadSummaryById[coordinatorThreadId]?.title
                    : null,
                })}
                summary={summary}
                active={
                  coordinatorThreadId !== null &&
                  scopeThread(hostId, coordinatorThreadId) === activeThreadParam
                }
                needsAttention={needsAttention.has(projectId)}
                hasThreads={hub.threads.length > 0}
                expanded={!collapsed.isCollapsed(collapseKey)}
                onToggleExpanded={() => collapsed.toggle(collapseKey)}
                onOpenCoordinator={(threadId) => openHostThread(scopeThread(hostId, threadId))}
                onOpenSettings={(mode) => openSettings(projectId, mode)}
                onContextMenu={(position) => openMenu(projectId, position)}
              >
                {hub.threads.map((thread) => (
                  <RemoteThreadRow
                    key={thread.id}
                    hostId={hostId}
                    host={host}
                    thread={thread}
                    activeThreadParam={activeThreadParam}
                    orderedThreadIds={orderedThreadIds}
                  />
                ))}
              </SidebarHubRow>
            );
          })
        ) : (
          <div className="px-2 text-center text-ui text-muted-foreground/58">
            {resolveGroupsListEmptyState({ threadsHydrated: hydrated, groupCount: hubs.length }) ===
            "loading"
              ? "Loading hubs…"
              : "No hubs yet"}
          </div>
        )}
      </SidebarMenu>
      <SidebarArchivedHubs
        hubs={hubs.filter(isArchived).map((hub) => ({
          id: hub.id as ProjectId,
          label: hub.title,
          coordinatorIcon: summariesByProjectId.get(hub.id as ProjectId)?.coordinatorIcon,
        }))}
        onContextMenu={openMenu}
        onUnarchive={(projectId) => void unarchive(projectId)}
      />
      {menu && menuHub ? (
        <RemoteHubMenu
          key={`menu:${menuHub.id}`}
          hostId={hostId}
          host={host}
          hub={menuHub}
          projectRuns={projectRuns}
          menuPosition={menu.position}
          onMenuPositionChange={(position) => setMenu({ projectId: menu.projectId, position })}
          onEditCoordinator={
            summariesByProjectId.get(menu.projectId)?.configured
              ? () => {
                  setMenu({ projectId: menu.projectId, position: null });
                  openSettings(menu.projectId, "edit");
                }
              : undefined
          }
        />
      ) : null}
      <ProjectRunDialog controller={projectRuns} />
      <RenameDialog
        open={newHubOpen}
        title={`New hub on ${host}`}
        description="Create a hub container for coordinated work."
        initialValue=""
        placeholder="Hub name"
        saveLabel="Create hub"
        onOpenChange={setNewHubOpen}
        onSave={createHub}
      />
      {settings && settingsProject ? (
        <GroupSettingsDialog
          key={`settings:${settingsProject.id}`}
          open
          mode={settings.mode}
          projectId={settingsProject.id}
          projectName={settingsProject.name}
          workspacePath={settingsProject.cwd}
          defaultModelSelection={settingsProject.defaultModelSelection ?? null}
          allowDiscard={settings.discardable === true}
          onOpenChange={(open) => {
            if (!open) setSettings(null);
          }}
          onSaved={(overview) => {
            const threadId = overview.config?.coordinatorThreadId;
            if (settings.mode === "onboarding" && threadId) openCoordinatorWhenReady(threadId);
          }}
        />
      ) : null}
    </SidebarGroup>
  );
}

function RemoteHubMenu(props: {
  hostId: HostId;
  host: string;
  hub: RemoteCatalogProject;
  projectRuns: ReturnType<typeof useSidebarProjectRunController>;
  menuPosition: RemoteProjectMenuState;
  onMenuPositionChange: (position: RemoteProjectMenuState) => void;
  /** Left out until the hub has a coordinator. */
  onEditCoordinator: (() => void) | undefined;
}) {
  const { menu } = useRemoteProjectMenu({
    ...props,
    project: props.hub,
    threadIds: props.hub.threads.map((thread) => thread.id as ThreadId),
    coordinator: props.onEditCoordinator ? (
      <MenuItem
        className={SIDEBAR_CONTEXT_MENU_ITEM_CLASS_NAME}
        onClick={() => props.onEditCoordinator?.()}
      >
        <SidebarContextMenuIcon icon={BotIcon} />
        <span>Edit coordinator</span>
      </MenuItem>
    ) : null,
  });
  return menu;
}
