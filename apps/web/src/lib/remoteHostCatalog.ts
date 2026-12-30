// FILE: remoteHostCatalog.ts
// Purpose: Pure view model of one remote host's projects and threads for the sidebar.
// Layer: Sidebar support (read-only mirror of a host's shell snapshot)
// Exports: buildRemoteCatalogProjects, buildRemoteCatalogFromState,
//          buildRemoteHubsFromState, isHostHubThread, buildRemoteActivityThreadsFromState,
//          remoteHostSidebarStatus

import type {
  DesktopRemoteSshHostState,
  DesktopRemoteSshState,
  OrchestrationShellSnapshot,
  ProjectAgentSummary,
  ProjectId,
  ThreadCreationSource,
  ThreadId,
} from "@saint/contracts";
import { sshHostId, type HostId } from "@saint/shared/hostId";
import { isGroupContainerKind } from "@saint/shared/projectContainers";

import { isAutomationRunThread } from "@saint/shared/automationMode";
import { isSidechatThread, type SidechatIdentityFields } from "@saint/shared/sidechatThread";

import type { SidebarProjectSortOrder, SidebarThreadSortOrder } from "../appSettings";
import {
  sortProjectsForSidebar,
  sortThreadsForSidebar,
  type SidebarThreadSortInput,
} from "../components/Sidebar.logic";
import { isRemoteHostBusy, remoteHostRows } from "../components/settings/remoteHostsSettingsModel";
import type { AppState } from "../storeState";
import type { Thread } from "../types";
import { agentThreadParents, groupNestedThreads } from "./nestedThreads";

// Keep remoteHostCatalog pure (type-only import from appSettings) so leaf UI
// dialogs like CreateProjectDialog do not pull in appSettings/nativeApi.
const DEFAULT_REMOTE_THREAD_SORT_ORDER: SidebarThreadSortOrder = "created_at";
const DEFAULT_REMOTE_THREAD_ATTENTION_FIRST = false;

/** Which threads a host's hubs run, by hub project. */
type HubMembership = ReadonlyMap<
  ProjectId,
  Pick<ProjectAgentSummary, "coordinatorThreadId" | "memberThreadIds">
>;

export type RemoteCatalogThreadState = "running" | "attention" | "idle";

export interface RemoteCatalogThread {
  readonly id: string;
  readonly title: string;
  readonly state: RemoteCatalogThreadState;
  readonly createdAt: string;
  readonly updatedAt: string;
  /** Its subagent sessions (and theirs), oldest first; they list under it, not on their own. */
  readonly children: readonly RemoteCatalogThread[];
}

export interface RemoteCatalogProject {
  readonly id: string;
  readonly title: string;
  /** Folder on the host, never on this computer. */
  readonly workspaceRoot: string;
  readonly isPinned: boolean;
  /** Every listed thread in sidebar order; the row pages them like a local project's. */
  readonly threads: readonly RemoteCatalogThread[];
}

export interface RemoteCatalogSortOptions {
  readonly sortOrder?: SidebarThreadSortOrder | undefined;
  readonly attentionFirst?: boolean | undefined;
  readonly projectSortOrder?: SidebarProjectSortOrder | undefined;
  /** The "manual" order of this host's projects; ones it does not name follow by title. */
  readonly manualProjectOrder?: readonly string[] | undefined;
  readonly hideAutomationRunThreads?: boolean | undefined;
}

/** The few fields a catalog row needs; a shell snapshot and a host store both supply them. */
interface CatalogProjectInput {
  readonly id: string;
  readonly title: string;
  readonly kind?: string | undefined;
  readonly workspaceRoot: string;
  readonly isPinned?: boolean | undefined;
  readonly createdAt?: string | undefined;
  readonly updatedAt?: string | undefined;
}

interface CatalogThreadInput extends SidechatIdentityFields {
  readonly id: string;
  readonly projectId: string;
  readonly title: string;
  readonly updatedAt?: string | undefined;
  readonly archivedAt?: string | null | undefined;
  readonly parentThreadId?: string | null | undefined;
  readonly creationSource?: ThreadCreationSource | null | undefined;
  readonly sourceThreadId?: string | null | undefined;
  readonly isPinned?: boolean | undefined;
  readonly createdAt?: string | undefined;
  readonly latestUserMessageAt?: string | null | undefined;
  readonly snoozedUntil?: string | null | undefined;
  readonly snoozeReminderAt?: string | null | undefined;
  readonly latestTurn?: SidebarThreadSortInput["latestTurn"] | undefined;
  readonly lastVisitedAt?: string | undefined;
  readonly hasLiveTailWork?: boolean | undefined;
  readonly session?:
    | {
        readonly status?: string;
        readonly orchestrationStatus?: string;
        readonly activeTurnId?: string | null | undefined;
      }
    | null
    | undefined;
  readonly hasPendingApprovals?: boolean | undefined;
  readonly hasPendingUserInput?: boolean | undefined;
}

export function threadState(thread: CatalogThreadInput): RemoteCatalogThreadState {
  if (thread.hasPendingApprovals || thread.hasPendingUserInput) return "attention";
  const status = thread.session?.status;
  return status === "running" || status === "starting" || status === "connecting"
    ? "running"
    : "idle";
}

function toSidebarSortSession(
  session: CatalogThreadInput["session"],
): Thread["session"] | undefined {
  if (!session) return null;
  const rawStatus = session.status;
  const status =
    rawStatus === "starting" || rawStatus === "connecting"
      ? "connecting"
      : rawStatus === "running"
        ? "running"
        : rawStatus === "ready"
          ? "ready"
          : rawStatus === "error"
            ? "error"
            : rawStatus === "stopped" || rawStatus === "closed"
              ? "closed"
              : "disconnected";
  const orchestrationStatus =
    session.orchestrationStatus ??
    (rawStatus === "connecting" ? "starting" : (rawStatus ?? "idle"));
  return {
    status,
    orchestrationStatus,
    activeTurnId: session.activeTurnId ?? undefined,
  } as Thread["session"];
}

function toSidebarSortInput(thread: CatalogThreadInput): {
  readonly id: string;
  readonly source: CatalogThreadInput;
} & SidebarThreadSortInput {
  return {
    id: thread.id,
    source: thread,
    createdAt: thread.createdAt ?? thread.updatedAt ?? "",
    updatedAt: thread.updatedAt,
    latestUserMessageAt: thread.latestUserMessageAt,
    snoozeReminderAt: thread.snoozeReminderAt,
    latestTurn: thread.latestTurn,
    lastVisitedAt: thread.lastVisitedAt,
    hasLiveTailWork: thread.hasLiveTailWork,
    session: toSidebarSortSession(thread.session),
  };
}

function toCatalogThreadEntry(
  thread: CatalogThreadInput,
  nestedByParent?: ReadonlyMap<string, readonly CatalogThreadInput[]>,
): RemoteCatalogThread {
  return {
    id: thread.id,
    title: thread.title,
    state: threadState(thread),
    createdAt: thread.createdAt ?? thread.updatedAt ?? "",
    updatedAt: thread.updatedAt ?? "",
    children: nestedByParent
      ? (nestedByParent.get(thread.id) ?? []).map((child) =>
          toCatalogThreadEntry(child, nestedByParent),
        )
      : [],
  };
}

function buildCatalog(
  allProjects: readonly CatalogProjectInput[],
  allThreads: readonly CatalogThreadInput[],
  options?: RemoteCatalogSortOptions,
): RemoteCatalogProject[] {
  const sortOrder = options?.sortOrder ?? DEFAULT_REMOTE_THREAD_SORT_ORDER;
  const attentionFirst = options?.attentionFirst ?? DEFAULT_REMOTE_THREAD_ATTENTION_FIRST;
  // The same rows this computer's list leaves out: side chats live in their chat's dock and
  // snoozed chats in the Snoozed section.
  const live = allThreads.filter(
    (thread) =>
      !thread.archivedAt &&
      thread.snoozedUntil == null &&
      !isSidechatThread(thread) &&
      !(
        options?.hideAutomationRunThreads &&
        !thread.isPinned &&
        isAutomationRunThread({ creationSource: thread.creationSource ?? null })
      ),
  );
  const agentParents = agentThreadParents(live);
  const nestedByParent = groupNestedThreads(live, agentParents);
  const threadsByProject = new Map<string, CatalogThreadInput[]>();
  for (const thread of live) {
    if (thread.parentThreadId || agentParents.has(thread.id)) continue;
    const list = threadsByProject.get(thread.projectId);
    if (list) list.push(thread);
    else threadsByProject.set(thread.projectId, [thread]);
  }
  const projects = allProjects.filter((project) => project.kind === "project");
  const byTitle = projects.toSorted((a, b) => a.title.localeCompare(b.title));
  const projectSortOrder = options?.projectSortOrder ?? "manual";
  const manualOrder = options?.manualProjectOrder ?? [];
  const manualIndex = (id: string) => {
    const index = manualOrder.indexOf(id);
    return index < 0 ? manualOrder.length : index;
  };
  const orderedProjects =
    projectSortOrder === "manual"
      ? byTitle.toSorted((a, b) => manualIndex(a.id) - manualIndex(b.id))
      : sortProjectsForSidebar(
          byTitle.map((project) => ({
            id: project.id as ProjectId,
            name: project.title,
            createdAt: project.createdAt,
            updatedAt: project.updatedAt,
            source: project,
          })),
          live.map((thread) => ({
            ...toSidebarSortInput(thread),
            projectId: thread.projectId as ProjectId,
          })),
          projectSortOrder,
        ).map((entry) => entry.source);
  return (
    orderedProjects
      .map((project) => {
        const sortedThreads = sortThreadsForSidebar(
          (threadsByProject.get(project.id) ?? []).map(toSidebarSortInput),
          sortOrder,
          { attentionFirst },
        ).map((entry) => toCatalogThreadEntry(entry.source, nestedByParent));
        return {
          id: project.id,
          title: project.title,
          workspaceRoot: project.workspaceRoot,
          isPinned: project.isPinned === true,
          threads: sortedThreads,
        };
      })
      // Pinned projects first, like this computer's list.
      .toSorted((a, b) => Number(b.isPinned) - Number(a.isPinned))
  );
}

/**
 * Standard projects of a host with their live (not archived, not sub-agent)
 * threads, ordered with the same sidebar thread sort rules as local projects.
 * Chats, studios and groups stay on the host's own UI.
 */
export function buildRemoteCatalogProjects(
  snapshot: OrchestrationShellSnapshot,
  options?: RemoteCatalogSortOptions,
): RemoteCatalogProject[] {
  return buildCatalog(
    snapshot.projects.map((project) => ({
      id: project.id,
      title: project.title,
      kind: project.kind,
      workspaceRoot: project.workspaceRoot,
      isPinned: project.isPinned,
      createdAt: project.createdAt,
      updatedAt: project.updatedAt,
    })),
    snapshot.threads,
    options,
  );
}

function toCatalogProject(project: AppState["projects"][number]): CatalogProjectInput {
  return {
    id: project.id,
    title: project.name,
    kind: project.kind,
    workspaceRoot: project.cwd,
    isPinned: project.isPinned,
    createdAt: project.createdAt,
    updatedAt: project.updatedAt,
  };
}

/** The same catalog read from a host's store, which a shell stream keeps current. */
export function buildRemoteCatalogFromState(
  state: Pick<AppState, "projects" | "sidebarThreadSummaryById">,
  options?: RemoteCatalogSortOptions,
): RemoteCatalogProject[] {
  return buildCatalog(
    state.projects.map(toCatalogProject),
    Object.values(state.sidebarThreadSummaryById),
    options,
  );
}

/**
 * A host's running and attention-needing threads (including subagent sessions),
 * across all standard projects, in
 * stable creation-time order so active rows never jump while emitting updates.
 */
export function buildRemoteActivityThreadsFromState(
  state: Pick<AppState, "projects" | "sidebarThreadSummaryById">,
): RemoteCatalogThread[] {
  const standardProjectIds = new Set(
    state.projects.filter((project) => project.kind === "project").map((project) => project.id),
  );
  const active = Object.values(state.sidebarThreadSummaryById)
    .filter(
      (thread) =>
        !thread.archivedAt &&
        standardProjectIds.has(thread.projectId) &&
        threadState(thread) !== "idle",
    )
    .map(toSidebarSortInput);
  return sortThreadsForSidebar(active, "created_at", { attentionFirst: false }).map((entry) =>
    toCatalogThreadEntry(entry.source),
  );
}

export type RemoteHostSidebarStatus = "connected" | "connecting" | "error" | "offline";

/** Dot state for a host row: busy phases read as connecting, `idle` as offline. */
export function remoteHostSidebarStatus(
  state: DesktopRemoteSshHostState | null,
): RemoteHostSidebarStatus {
  if (!state || state.phase === "idle") return "offline";
  if (state.phase === "connected") return "connected";
  if (state.phase === "error") return "error";
  return isRemoteHostBusy(state) ? "connecting" : "offline";
}

/** Whether a thread belongs to one of a host's hubs: its coordinator, its chats or a worker. */
export function isHostHubThread(
  state: Pick<AppState, "projects" | "sidebarThreadSummaryById">,
  summaries: HubMembership,
  threadId: ThreadId,
): boolean {
  const projectId = state.sidebarThreadSummaryById[threadId]?.projectId;
  if (
    projectId !== undefined &&
    state.projects.some((project) => project.id === projectId && isGroupContainerKind(project.kind))
  ) {
    return true;
  }
  return [...summaries.values()].some((summary) => summary.memberThreadIds?.includes(threadId));
}

/**
 * A host's hubs with their chats and the workers they run in linked projects, in the order of the
 * host's projects. The coordinator is the hub's own row, so it is left out of the threads.
 */
export function buildRemoteHubsFromState(
  state: Pick<AppState, "projects" | "sidebarThreadSummaryById">,
  summaries: HubMembership,
  options?: RemoteCatalogSortOptions,
): RemoteCatalogProject[] {
  const hubByMember = new Map<string, string>();
  const coordinators = new Set<string>();
  for (const [projectId, summary] of summaries) {
    if (summary.coordinatorThreadId) coordinators.add(summary.coordinatorThreadId);
    for (const threadId of summary.memberThreadIds ?? []) hubByMember.set(threadId, projectId);
  }
  return buildCatalog(
    state.projects
      .filter((project) => isGroupContainerKind(project.kind))
      .map((project) => ({ ...toCatalogProject(project), kind: "project" })),
    Object.values(state.sidebarThreadSummaryById)
      .filter((thread) => !coordinators.has(thread.id))
      .map((thread) => {
        const projectId = hubByMember.get(thread.id);
        return projectId === undefined ? thread : { ...thread, projectId };
      }),
    options,
  );
}

/** Hosts that are connected right now, by their SSH name and host id. */
export function connectedRemoteHosts(
  state: DesktopRemoteSshState | null,
): ReadonlyArray<{ host: string; hostId: HostId }> {
  return (state ? remoteHostRows(state) : []).flatMap((row) =>
    row.state?.hostKey && remoteHostSidebarStatus(row.state) === "connected"
      ? [{ host: row.host, hostId: sshHostId(row.state.hostKey) }]
      : [],
  );
}
