// FILE: RemoteHostsSidebarSection.tsx
// Purpose: Connected SSH hosts in the sidebar: their projects and threads in the Projects list,
//          their running chats under Activity, and Add project on a host. A host's chats open in
//          this window by host-qualified route id.
// Layer: Sidebar UI (renders only while the remote SSH bridge reports hosts)
// Exports: RemoteHostProjects, RemoteHostActivity, RemoteHostStoreSync, AddProjectOnHostButton,
//          useRemoteChatNeedsAnswer

import {
  ProjectId,
  type DesktopRemoteSshHostState,
  type DesktopRemoteSshState,
  type SpaceId,
  type ThreadId,
} from "@saint/contracts";
import { scopeProject, scopeThread, sshHostId, type HostId } from "@saint/shared/hostId";
import { useNavigate, useParams } from "@tanstack/react-router";
import { useMemo, useRef, useState, useSyncExternalStore, type RefObject } from "react";

import { useAppSettings } from "~/appSettings";
import { toastManager } from "~/components/ui/toast";
import { useRemoteHostActivityThreads, useRemoteHostCatalog } from "~/hooks/useRemoteHostCatalog";
import { useRemoteHostStoreSync } from "~/hooks/useRemoteHostStoreSync";
import { useSidebarProjectRunController } from "~/hooks/useSidebarProjectRunController";
import { useRemoteSshState } from "~/hooks/useRemoteSshState";
import { reconnectRemoteHost } from "~/hosts/hostReconnect";
import { HostScope } from "~/hosts/hostScope";
import { hostStores } from "~/hosts/hostStores";
import { useDismissedThreadStatusKeys } from "~/hooks/useDismissedThreadStatusKeys";
import { usePinnedThreadsStore } from "~/pinnedThreadsStore";
import { useStore } from "~/store";
import { useThreadSelectionStore } from "~/threadSelectionStore";
import { useHostThreadActions } from "~/hooks/useHostThreadActions";
import { addHostProject } from "~/hosts/hostThreadCreate";
import { moveProjectInOrder, useRemoteProjectOrderStore } from "~/remoteProjectOrderStore";
import type { Project, Space } from "~/types";
import {
  isRemoteProjectInSpace,
  knownSpace,
  useRemoteProjectSpacesStore,
} from "~/remoteProjectSpacesStore";
import type { VoidSpacePresentation } from "~/lib/spaceGrouping";
import { MoveToSpaceMenu } from "./MoveToSpaceMenu";
import { useRemoteCollapsed } from "./useRemoteCollapsed";
import { useRemoteProjectMenu } from "./useRemoteProjectMenu";
import { DisclosureChevron } from "./ui/DisclosureChevron";
import {
  AddPlusIcon,
  CodeReviewIcon,
  MonitorIcon,
  NewThreadIcon,
  RefreshCwIcon,
  ServerIcon,
  TerminalIcon,
  TrashCanIcon,
} from "~/lib/icons";
import { cn } from "~/lib/utils";
import {
  connectedRemoteHosts,
  remoteHostSidebarStatus,
  threadState,
  type RemoteCatalogProject,
  type RemoteHostSidebarStatus,
} from "~/lib/remoteHostCatalog";
import {
  SIDEBAR_HEADER_ROW_CLASS_NAME,
  SIDEBAR_NESTED_LIST_GAP_CLASS_NAME,
  SIDEBAR_ROW_HOVER_CLASS_NAME,
  SIDEBAR_ROW_IDLE_TEXT_CLASS_NAME,
} from "~/sidebarRowStyles";
import {
  remoteHostRows,
  resolveEffectiveRemoteHostStatus,
} from "./settings/remoteHostsSettingsModel";
import { ComposerPickerMenuPopup } from "./chat/ComposerPickerMenuPopup";
import { GitLabAuthControl } from "./GitLabAuthControl";
import { ProjectRunDialog } from "./ProjectRunDialog";
import { RemoteThreadRow } from "./RemoteThreadRow";
import { SIDEBAR_CONTEXT_MENU_ITEM_CLASS_NAME } from "./sidebarContextMenuStyles";
import { ProjectHoverCardContent } from "./ProjectHoverCardContent";
import {
  getVisibleSidebarEntriesForPreview,
  resolveProjectStatusIndicator,
  resolveSidebarThreadListPaging,
} from "./Sidebar.logic";
import { createProjectHoverCardAnchor } from "./sidebarHoverCardAnchors";
import {
  SIDEBAR_HOVER_CARD_POPUP_PROPS,
  SIDEBAR_HOVER_CARD_SURFACE_CLASS_NAME,
  SIDEBAR_HOVER_CARD_TRIGGER_PROPS,
} from "./sidebarHoverCardStyles";
import { LazySidebarPreviewCard } from "./SidebarLazyHoverCard";
import {
  SidebarSortableProjects,
  type SortableProjectHandleProps,
} from "./SidebarSortableProjects";
import { SidebarProjectHeaderRow } from "./SidebarProjectHeaderRow";
import {
  SidebarThreadPagingRow,
  THREAD_PREVIEW_LIMIT,
  THREAD_PREVIEW_PAGE_SIZE,
} from "./SidebarThreadPagingRow";
import { PreviewCardPopup, PreviewCardTrigger } from "./ui/preview-card";
import { resolveHostThreadStatus } from "./useRemoteThreadMenu";
import { SidebarIconButton } from "./SidebarIconButton";
import { Menu, MenuItem, MenuTrigger } from "./ui/menu";
import { SidebarMenu, SidebarMenuButton, SidebarMenuItem } from "./ui/sidebar";
import { Tooltip, TooltipPopup, TooltipTrigger } from "./ui/tooltip";

const STATUS_DOT_CLASS_NAME: Record<RemoteHostSidebarStatus, string> = {
  connected: "bg-success",
  connecting: "bg-warning animate-pulse",
  error: "bg-destructive",
  offline: "bg-muted-foreground/40",
};

function StatusDot(props: { className: string }) {
  return <span aria-hidden className={cn("size-1.5 shrink-0 rounded-full", props.className)} />;
}

const NO_PROJECTS: readonly Project[] = [];

/** This computer's Spaces, which the hosts' projects can be filed in. */
export interface SidebarSpaces {
  readonly activeSpaceId: SpaceId | null;
  readonly all: readonly Space[];
  readonly voidSpace: VoidSpacePresentation;
}

interface RemoteProjectRowProps {
  /** Set while projects sort manually: the header is the drag handle. */
  dragHandleProps?: SortableProjectHandleProps | undefined;
  /** True once a drag ends, so the click it releases does not fold the project. */
  suppressClickRef: RefObject<boolean>;
  hostId: HostId;
  host: string;
  hostKey: string;
  project: RemoteCatalogProject;
  offline: boolean;
  activeThreadParam: string | null;
  collapsed: ReturnType<typeof useRemoteCollapsed>;
  /** The host's dev servers; one controller (and Start dev dialog) serves all its rows. */
  projectRuns: ReturnType<typeof useSidebarProjectRunController>;
  spaces: SidebarSpaces;
  /** Where this project's right-click menu is open, if it is. */
  menuPosition: { x: number; y: number } | null;
  onMenuPositionChange: (position: { x: number; y: number } | null) => void;
}

/**
 * A host's project, drawn with the same header, hover card, paging and right-click menu as this
 * computer's projects (minus what needs the folder on this machine), acting on the host.
 */
function RemoteProjectRow(props: RemoteProjectRowProps) {
  return (
    <HostScope hostId={props.hostId}>
      <RemoteProjectRowBody {...props} />
    </HostScope>
  );
}

function RemoteProjectRowBody(props: RemoteProjectRowProps) {
  const { hostId, host, hostKey, project, offline, activeThreadParam, collapsed } = props;
  const { dragHandleProps, suppressClickRef, spaces } = props;
  const navigate = useNavigate();
  const { startThread } = useHostThreadActions();
  const projectId = ProjectId.makeUnsafe(project.id);
  const projectCollapseKey = `project:${hostKey}:${project.id}`;
  const projectOpen = !collapsed.isCollapsed(projectCollapseKey);
  const scopedProjectId = scopeProject(hostId, projectId);
  const filedSpace = useRemoteProjectSpacesStore((store) =>
    knownSpace(store.spaceByProjectId[scopedProjectId], spaces.all),
  );
  const { menu, appearance, isPinned, isRunning, togglePin, editProject, removeProject } =
    useRemoteProjectMenu({
      hostId,
      host,
      project,
      threadIds: project.threads.map((thread) => thread.id as ThreadId),
      projectRuns: props.projectRuns,
      menuPosition: props.menuPosition,
      onMenuPositionChange: props.onMenuPositionChange,
      moveToSpace: (
        <MoveToSpaceMenu
          value={filedSpace}
          spaces={spaces.all}
          voidSpace={spaces.voidSpace}
          allowEverySpace
          onSelect={(spaceId) => {
            props.onMenuPositionChange(null);
            useRemoteProjectSpacesStore.getState().fileProject(scopedProjectId, spaceId);
          }}
        />
      ),
    });
  const summaries = useStore((store) => store.sidebarThreadSummaryById);
  const pinnedThreadIds = usePinnedThreadsStore((store) => store.pinnedThreadIds);
  const dismissedKeys = useDismissedThreadStatusKeys();
  // Pinned chats list in the sidebar's Pinned section instead, which only shows live hosts.
  const listedThreads = offline
    ? project.threads
    : project.threads.filter(
        (thread) =>
          summaries[thread.id as ThreadId]?.isPinned !== true &&
          !pinnedThreadIds.includes(scopeThread(hostId, thread.id as ThreadId)),
      );
  const paging = resolveSidebarThreadListPaging({
    totalCount: listedThreads.length,
    baseLimit: THREAD_PREVIEW_LIMIT,
    pageSize: THREAD_PREVIEW_PAGE_SIZE,
    requestedExtraPages: collapsed.extraPages(projectCollapseKey),
  });
  const { visibleEntries } = getVisibleSidebarEntriesForPreview({
    entries: listedThreads.map((thread) => ({ rowId: thread.id as ThreadId, thread })),
    activeEntryId: listedThreads.find(
      (thread) => scopeThread(hostId, thread.id as ThreadId) === activeThreadParam,
    )?.id as ThreadId | undefined,
    previewLimit: paging.previewLimit,
  });
  const orderedThreadIds = listedThreads.map((thread) => thread.id as ThreadId);
  const status = projectOpen
    ? null
    : resolveProjectStatusIndicator(
        Object.values(summaries)
          .filter(
            (thread) =>
              thread.projectId === projectId && !thread.archivedAt && thread.snoozedUntil == null,
          )
          .map((thread) => resolveHostThreadStatus(hostId, thread, dismissedKeys)),
      );
  const hoverAnchorId = `${hostId}:${project.id}`;
  return (
    <>
      <LazySidebarPreviewCard
        renderPopup={() => (
          <PreviewCardPopup
            {...SIDEBAR_HOVER_CARD_POPUP_PROPS}
            anchor={createProjectHoverCardAnchor(hoverAnchorId)}
            className={SIDEBAR_HOVER_CARD_SURFACE_CLASS_NAME}
          >
            <ProjectHoverCardContent
              name={project.title}
              cwd={project.workspaceRoot}
              appearance={appearance}
              isPinned={isPinned}
              chatCount={project.threads.length}
              path={`${host}:${project.workspaceRoot}`}
              onTogglePin={togglePin}
              onEditProject={editProject}
            />
          </PreviewCardPopup>
        )}
      >
        <PreviewCardTrigger
          {...SIDEBAR_HOVER_CARD_TRIGGER_PROPS}
          render={
            <div
              // One step in from its host's row.
              className="group/project-header relative ml-2"
              data-project-hover-anchor={hoverAnchorId}
            />
          }
        >
          <SidebarProjectHeaderRow
            name={project.title}
            cwd={project.workspaceRoot}
            appearance={appearance}
            expanded={projectOpen}
            isPinned={isPinned}
            isRunning={!offline && isRunning}
            status={status}
            onTogglePin={offline ? null : togglePin}
            toolbar={
              <>
                <SidebarIconButton
                  icon={CodeReviewIcon}
                  label={`Open code review for ${project.title} on ${host}`}
                  tooltip="Code review"
                  tooltipSide="top"
                  onClick={() =>
                    void navigate({ to: "/pull-requests", search: { host: hostId, projectId } })
                  }
                />
                <SidebarIconButton
                  icon={TerminalIcon}
                  label={`Create new terminal thread in ${project.title} on ${host}`}
                  tooltip="New terminal thread"
                  tooltipSide="top"
                  onClick={() =>
                    void startThread(hostId, host, projectId, { entryPoint: "terminal" })
                  }
                />
                <SidebarIconButton
                  icon={NewThreadIcon}
                  label={`Create new thread in ${project.title} on ${host}`}
                  tooltip="New thread"
                  tooltipSide="top"
                  onClick={() => void startThread(hostId, host, projectId)}
                />
                <SidebarIconButton
                  icon={TrashCanIcon}
                  label={`Remove project ${project.title} on ${host}`}
                  tooltip="Remove project"
                  tooltipSide="top"
                  className="hover:text-destructive"
                  onClick={removeProject}
                />
              </>
            }
            buttonProps={{
              ref: dragHandleProps?.setActivatorNodeRef,
              className: dragHandleProps ? "cursor-grab active:cursor-grabbing" : "cursor-pointer",
              ...dragHandleProps?.attributes,
              ...dragHandleProps?.listeners,
              "aria-expanded": projectOpen,
              onPointerDownCapture: () => {
                suppressClickRef.current = false;
              },
              onClick: () => {
                if (suppressClickRef.current) {
                  suppressClickRef.current = false;
                  return;
                }
                useThreadSelectionStore.getState().clearSelection();
                collapsed.toggle(projectCollapseKey);
              },
              onContextMenu: (event) => {
                event.preventDefault();
                if (offline) return;
                props.onMenuPositionChange({ x: event.clientX, y: event.clientY });
              },
            }}
          />
        </PreviewCardTrigger>
      </LazySidebarPreviewCard>
      {menu}
      {projectOpen ? (
        <SidebarMenu className={cn(SIDEBAR_NESTED_LIST_GAP_CLASS_NAME, "pt-0.5")}>
          {visibleEntries.map(({ thread }) => (
            <RemoteThreadRow
              key={thread.id}
              hostId={hostId}
              host={host}
              thread={thread}
              activeThreadParam={activeThreadParam}
              orderedThreadIds={orderedThreadIds}
            />
          ))}
          <SidebarThreadPagingRow
            canShowMore={paging.canShowMore && visibleEntries.length < listedThreads.length}
            canShowLess={paging.canShowLess}
            onShowMore={() =>
              collapsed.setExtraPages(projectCollapseKey, paging.effectiveExtraPages + 1)
            }
            onShowLess={() =>
              collapsed.setExtraPages(projectCollapseKey, paging.effectiveExtraPages - 1)
            }
          />
        </SidebarMenu>
      ) : null}
    </>
  );
}

/** Reconnects a host from its sidebar header; the same action the automatic retry runs. */
function useReconnectHost(input: {
  host: string;
  hostKey: string;
  remoteRoot: string | null;
  hostState: DesktopRemoteSshHostState | null;
}) {
  const [busy, setBusy] = useState(false);
  const reconnect = async () => {
    if (busy) return;
    setBusy(true);
    try {
      await reconnectRemoteHost(input);
    } catch (error) {
      toastManager.add({
        type: "error",
        title: `Could not reconnect to ${input.host}`,
        description: error instanceof Error ? error.message : String(error),
      });
    } finally {
      setBusy(false);
    }
  };
  return { busy, reconnect: () => void reconnect() };
}

/** One host's group: a header that collapses it, then its projects and their threads. */
function RemoteHostGroup(props: {
  host: string;
  hostKey: string;
  remoteRoot: string | null;
  hostState: DesktopRemoteSshHostState | null;
  activeThreadParam: string | null;
  collapsed: ReturnType<typeof useRemoteCollapsed>;
  spaces: SidebarSpaces;
}) {
  const { host, hostKey, hostState, activeThreadParam, collapsed } = props;
  const hostId = sshHostId(hostKey);
  const catalog = useRemoteHostCatalog(hostKey);
  const streamStatus = useSyncExternalStore(
    hostStores.subscribe,
    () => hostStores.status(hostId),
    () => null,
  );
  const hydrated = useSyncExternalStore(
    hostStores.subscribe,
    () => hostStores.peek(hostId)?.getState().threadsHydrated ?? false,
    () => false,
  );
  const effective = resolveEffectiveRemoteHostStatus(hostState, streamStatus, hydrated);
  const status: RemoteHostSidebarStatus =
    effective.tone === "disconnected" ? "offline" : effective.tone;
  // Offline hosts keep their last known rows, dimmed; their chats open read-only.
  const offline = effective.offline || catalog.status === "error";
  const hostProjects = useSyncExternalStore(
    hostStores.subscribe,
    () => hostStores.peek(hostId)?.getState().projects ?? NO_PROJECTS,
    () => NO_PROJECTS,
  );
  // Only a live host is asked for its scripts and listening ports.
  const runnableProjects = streamStatus?.status === "live" ? hostProjects : NO_PROJECTS;
  const projectById = useMemo(
    () => new Map(hostProjects.map((project) => [project.id, project])),
    [hostProjects],
  );
  const [menu, setMenu] = useState<{
    projectId: ProjectId;
    position: { x: number; y: number };
  } | null>(null);
  const projectRuns = useSidebarProjectRunController({
    projects: runnableProjects,
    projectById,
    homeDir: null,
    chatWorkspaceRoot: null,
    menuProjectId: menu?.projectId ?? null,
    remote: { hostId, alias: host },
  });
  const { busy: reconnecting, reconnect } = useReconnectHost({
    host,
    hostKey,
    remoteRoot: props.remoteRoot,
    hostState,
  });
  const needsReconnect =
    effective.tone !== "connecting" && (effective.needsReconnect || catalog.status === "error");
  const label = `${host} · ${effective.statusLine}`;
  const hostCollapseKey = `host:${hostKey}`;
  const hostOpen = !collapsed.isCollapsed(hostCollapseKey);
  const { settings } = useAppSettings();
  const isManualSort = settings.sidebarProjectSortOrder === "manual";
  const suppressClickRef = useRef(false);
  const spaceByProjectId = useRemoteProjectSpacesStore((store) => store.spaceByProjectId);
  const allProjectIds = catalog.projects.map((project) => ProjectId.makeUnsafe(project.id));
  const projectIds = allProjectIds.filter((projectId) =>
    isRemoteProjectInSpace(
      spaceByProjectId[scopeProject(hostId, projectId)],
      props.spaces.activeSpaceId,
      props.spaces.all,
    ),
  );
  const projectListClassName = cn(SIDEBAR_NESTED_LIST_GAP_CLASS_NAME, "pt-0.5");
  const renderProject = (projectId: ProjectId, dragHandleProps?: SortableProjectHandleProps) => {
    const project = catalog.projects.find((candidate) => candidate.id === projectId);
    return project ? (
      <RemoteProjectRow
        hostId={hostId}
        host={host}
        hostKey={hostKey}
        project={project}
        offline={offline}
        activeThreadParam={activeThreadParam}
        collapsed={collapsed}
        projectRuns={projectRuns}
        spaces={props.spaces}
        menuPosition={menu?.projectId === projectId ? menu.position : null}
        onMenuPositionChange={(position) => setMenu(position && { projectId, position })}
        dragHandleProps={dragHandleProps}
        suppressClickRef={suppressClickRef}
      />
    ) : null;
  };

  return (
    <SidebarMenuItem className={cn("rounded-md", offline && "opacity-60")}>
      <div className="flex items-center">
        <Tooltip>
          <TooltipTrigger
            render={
              <SidebarMenuButton
                size="sm"
                aria-expanded={hostOpen}
                className={cn(
                  SIDEBAR_HEADER_ROW_CLASS_NAME,
                  SIDEBAR_ROW_IDLE_TEXT_CLASS_NAME,
                  SIDEBAR_ROW_HOVER_CLASS_NAME,
                  "min-w-0 flex-1",
                )}
                onClick={() => collapsed.toggle(hostCollapseKey)}
              />
            }
          >
            <ServerIcon aria-hidden className="size-3.5 shrink-0 text-muted-foreground/79" />
            <span className="min-w-0 flex-1 truncate">{host}</span>
            <StatusDot
              className={
                STATUS_DOT_CLASS_NAME[
                  status === "connected" && catalog.status === "error" ? "error" : status
                ]
              }
            />
            <DisclosureChevron open={hostOpen} className="size-3.5 shrink-0" />
          </TooltipTrigger>
          <TooltipPopup side="right">{catalog.message ?? label}</TooltipPopup>
        </Tooltip>
        <GitLabAuthControl hostId={hostId} host={host} offline={offline} />
        {offline ? null : (
          <SidebarIconButton
            icon={AddPlusIcon}
            label={`Add project on ${host}`}
            tooltip={`Add project on ${host}`}
            tooltipSide="top"
            className="mr-1 opacity-100"
            onClick={() => void addOnHost(hostId, host)}
          />
        )}
        {needsReconnect ? (
          <SidebarIconButton
            icon={RefreshCwIcon}
            label={`Reconnect ${host}`}
            tooltip={`Reconnect ${host}`}
            tooltipSide="top"
            disabled={reconnecting}
            {...(reconnecting ? { iconClassName: "size-3.5 animate-spin" } : {})}
            className="mr-1 opacity-100"
            onClick={reconnect}
          />
        ) : null}
      </div>
      {hostOpen ? (
        isManualSort ? (
          <SidebarSortableProjects
            projectIds={projectIds}
            className={projectListClassName}
            onDragStart={() => {
              suppressClickRef.current = true;
            }}
            onDragEnd={({ active, over }) => {
              if (!over) return;
              // Reorders the whole list, so projects filed in other Spaces keep their place.
              const next = moveProjectInOrder(
                allProjectIds,
                active.id as ProjectId,
                over.id as ProjectId,
              );
              if (next !== allProjectIds) {
                useRemoteProjectOrderStore.getState().setOrder(hostId, next);
              }
            }}
            onDragCancel={() => undefined}
            renderProject={renderProject}
          />
        ) : (
          <SidebarMenu className={projectListClassName}>
            {projectIds.map((projectId) => (
              <SidebarMenuItem key={projectId} className="rounded-md">
                {renderProject(projectId)}
              </SidebarMenuItem>
            ))}
          </SidebarMenu>
        )
      ) : null}
      <ProjectRunDialog controller={projectRuns} />
    </SidebarMenuItem>
  );
}

function useActiveThreadParam(): string | null {
  return useParams({
    strict: false,
    select: (params) => (params as { threadId?: string }).threadId ?? null,
  });
}

/**
 * Keeps every connected host's store fed for the app's lifetime, so a host's open chat, its
 * notifications and the quit check stay live whichever sidebar view is showing.
 */
export function RemoteHostStoreSync() {
  const state = useRemoteSshState();
  return state ? <RemoteHostStoreSyncFor state={state} /> : null;
}

function RemoteHostStoreSyncFor(props: { state: DesktopRemoteSshState }) {
  useRemoteHostStoreSync(props.state);
  return null;
}

/** The Remote area: one collapsible group per host, after this computer's projects. */
export function RemoteHostProjects(props: { state: DesktopRemoteSshState; spaces: SidebarSpaces }) {
  const activeThreadParam = useActiveThreadParam();
  const collapsed = useRemoteCollapsed();
  return remoteHostRows(props.state).map((row) => {
    const hostKey =
      row.state?.hostKey ??
      props.state.savedHosts.find((saved) => saved.host === row.host)?.hostKey ??
      null;
    if (!hostKey) return null;
    return (
      <RemoteHostGroup
        key={row.host}
        host={row.host}
        hostKey={hostKey}
        remoteRoot={row.savedRemoteRoot}
        hostState={row.state}
        activeThreadParam={activeThreadParam}
        collapsed={collapsed}
        spaces={props.spaces}
      />
    );
  });
}

function remoteChatNeedsAnswer(activeThreadParam: string | null): boolean {
  return hostStores
    .hostIds()
    .some(
      (hostId) =>
        hostStores.status(hostId).status === "live" &&
        Object.values(hostStores.get(hostId).getState().sidebarThreadSummaryById).some(
          (thread) =>
            !thread.archivedAt &&
            threadState(thread) === "attention" &&
            scopeThread(hostId, thread.id) !== activeThreadParam,
        ),
    );
}

/**
 * True while a connected host's chat other than the open one waits on an approval or an
 * answer (the Activity bell dot, which leaves out the open chat like this computer's do).
 */
export function useRemoteChatNeedsAnswer(): boolean {
  const activeThreadParam = useActiveThreadParam();
  return useSyncExternalStore(hostStores.subscribe, () => remoteChatNeedsAnswer(activeThreadParam));
}

/** A connected host's chats that need an answer or are running, kept in stable order. */
function RemoteHostActivityRows(props: {
  host: string;
  hostKey: string;
  hostState: DesktopRemoteSshHostState | null;
  activeThreadParam: string | null;
}) {
  const { host, hostKey, hostState, activeThreadParam } = props;
  const connected = remoteHostSidebarStatus(hostState) === "connected";
  const threads = useRemoteHostActivityThreads(connected ? hostKey : null);
  if (!connected) return null;
  const hostId = sshHostId(hostKey);
  return threads.map((thread) => (
    <RemoteThreadRow
      key={`${hostKey}:${thread.id}`}
      hostId={hostId}
      host={host}
      thread={thread}
      activeThreadParam={activeThreadParam}
      variant="pinned"
    />
  ));
}

/** Connected hosts' running and waiting chats, under this computer's Activity view. */
export function RemoteHostActivity(props: { state: DesktopRemoteSshState }) {
  const activeThreadParam = useActiveThreadParam();
  return remoteHostRows(props.state).map((row) =>
    row.state?.hostKey ? (
      <RemoteHostActivityRows
        key={row.host}
        host={row.host}
        hostKey={row.state.hostKey}
        hostState={row.state}
        activeThreadParam={activeThreadParam}
      />
    ) : null,
  );
}

async function addOnHost(hostId: HostId, host: string) {
  try {
    await addHostProject(hostId, host);
  } catch (error) {
    toastManager.add({
      type: "error",
      title: `Could not add the project on ${host}`,
      description: error instanceof Error ? error.message : String(error),
    });
  }
}

/**
 * The Projects list's Add project button. With a connected host it asks where the folder
 * lives: this computer (the usual flow) or the host, whose folders the remote picker browses.
 */
export function AddProjectOnHostButton(props: {
  state: DesktopRemoteSshState | null;
  onAddLocal: () => void;
}) {
  const hosts = connectedRemoteHosts(props.state);
  if (hosts.length === 0) {
    return (
      <SidebarIconButton
        icon={AddPlusIcon}
        label="Add project"
        onClick={props.onAddLocal}
        tooltip="Add project"
        tooltipSide="right"
      />
    );
  }
  return (
    <Menu>
      <SidebarIconButton
        render={<MenuTrigger />}
        icon={AddPlusIcon}
        label="Add project"
        tooltip="Add project"
        tooltipSide="right"
      />
      <ComposerPickerMenuPopup align="end" side="bottom" className="min-w-44">
        <MenuItem className={SIDEBAR_CONTEXT_MENU_ITEM_CLASS_NAME} onClick={props.onAddLocal}>
          <MonitorIcon aria-hidden className="size-3.5 shrink-0" />
          <span className="min-w-0 flex-1 truncate">This computer</span>
        </MenuItem>
        {hosts.map(({ host, hostId }) => (
          <MenuItem
            key={hostId}
            className={SIDEBAR_CONTEXT_MENU_ITEM_CLASS_NAME}
            onClick={() => void addOnHost(hostId, host)}
          >
            <ServerIcon aria-hidden className="size-3.5 shrink-0" />
            <span className="min-w-0 flex-1 truncate">{host}</span>
          </MenuItem>
        ))}
      </ComposerPickerMenuPopup>
    </Menu>
  );
}
