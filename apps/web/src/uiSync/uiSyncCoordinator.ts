// FILE: uiSyncCoordinator.ts
// Purpose: Bidirectional N-device real-time workspace UI sync coordinator connecting local Zustand
//          and localStorage stores to the server's `uiSync` broadcast hub.
// Layer: Web sync engine

import type {
  ProjectId,
  SpaceId,
  ThreadId,
  UiSyncOp,
  UiSyncSeedInput,
  UiSyncState,
  UiSyncStreamEvent,
} from "@saint/contracts";
import {
  parseScopedProjectId,
  parseScopedThreadId,
  type ScopedProjectId,
  type ScopedThreadId,
} from "@saint/shared/hostId";

import {
  applyExternalSidebarUiState,
  persistSidebarUiState,
  readSidebarUiState,
  subscribeSidebarUiStateWrites,
} from "~/components/Sidebar.uiState";
import { useComposerDraftStore, type DraftThreadEnvMode } from "~/composerDraftStore";
import { isElectron } from "~/env";
import { dispatchLocalStorageChange } from "~/hooks/useLocalStorage";
import {
  applyExternalThemeMode,
  readCurrentThemeMode,
  subscribeThemeStoreChanges,
} from "~/hooks/useTheme";
import { parseProjectAppearance } from "~/lib/projectAppearance";
import { readLocalNativeApi } from "~/nativeApi";
import { useNestedThreadsStore } from "~/nestedThreadsStore";
import { usePinnedProjectAgentsStore } from "~/pinnedProjectAgentsStore";
import { usePinnedProjectsStore } from "~/pinnedProjectsStore";
import { usePinnedThreadsStore } from "~/pinnedThreadsStore";
import { useSpacesUiStore } from "~/spacesUiStore";
import { persistAppStateNow, useStore } from "~/store";
import { projectCwdKey, rememberProjectState } from "~/storePersistence";
import {
  detectLocalDeviceMetadata,
  isEarlierUiSyncClientId,
  useUiSyncPresenceStore,
} from "./uiSyncPresenceStore";
import { changedSidebarSettings } from "./uiSyncSidebarSettings";
import { queuedTurnsKeyChanged, reconcileQueuedTurns } from "./uiSyncQueuedTurns";

const APP_SETTINGS_STORAGE_KEY = "saint:app-settings:v1";
const REMOTE_COLLAPSED_STORAGE_KEY = "saint:sidebar:remote-collapsed";
const DRAFT_SYNC_DEBOUNCE_MS = 220;
const PRESENCE_HEARTBEAT_MS = 30_000;

let applyingRemoteSyncDepth = 0;

function withRemoteSyncGuard(fn: () => void): void {
  applyingRemoteSyncDepth += 1;
  try {
    fn();
  } finally {
    applyingRemoteSyncDepth -= 1;
  }
}

export function isApplyingRemoteUiSync(): boolean {
  return applyingRemoteSyncDepth > 0;
}

function readJsonRecord(key: string): Record<string, unknown> {
  if (typeof window === "undefined") return {};
  try {
    const raw = window.localStorage.getItem(key);
    if (!raw) return {};
    const parsed = JSON.parse(raw);
    return parsed && typeof parsed === "object" && !Array.isArray(parsed)
      ? (parsed as Record<string, unknown>)
      : {};
  } catch {
    return {};
  }
}

function readStringArrayStorage(key: string): string[] {
  if (typeof window === "undefined") return [];
  try {
    const raw = window.localStorage.getItem(key);
    if (!raw) return [];
    const parsed = JSON.parse(raw);
    return Array.isArray(parsed)
      ? parsed.filter((value): value is string => typeof value === "string" && value.length > 0)
      : [];
  } catch {
    return [];
  }
}

function writeRemoteCollapsedKeys(keys: readonly string[]): void {
  if (typeof window === "undefined") return;
  try {
    window.localStorage.setItem(REMOTE_COLLAPSED_STORAGE_KEY, JSON.stringify([...keys]));
    dispatchLocalStorageChange(REMOTE_COLLAPSED_STORAGE_KEY);
  } catch {
    // Ignore storage quota errors.
  }
}

type SidebarPatchInput = {
  readonly [K in keyof UiSyncState["sidebar"]]?: UiSyncState["sidebar"][K] | undefined;
};

function getQueuedTurnText(
  turn: { kind: "chat"; prompt: string } | { kind: "plan-follow-up"; text: string },
): string {
  return turn.kind === "chat" ? turn.prompt : turn.text;
}

function patchWorkspaceAppSettingsLocal(patch: SidebarPatchInput): void {
  if (typeof window === "undefined") return;
  const current = readJsonRecord(APP_SETTINGS_STORAGE_KEY);
  let changed = false;
  const next: Record<string, unknown> = { ...current };
  const keys = [
    "showAutomationRunThreads",
    "showChatsSection",
    "showGroupsSection",
    "sidebarProjectSortOrder",
    "sidebarThreadSortOrder",
    "sidebarThreadAttentionFirst",
    "railItemOrder",
    "hiddenRailItems",
    "railShortcuts",
    "learnAutomationIds",
  ] as const;
  for (const key of keys) {
    const incoming = patch[key];
    if (incoming === undefined) continue;
    if (JSON.stringify(current[key]) !== JSON.stringify(incoming)) {
      next[key] = incoming;
      changed = true;
    }
  }
  if (!changed) return;
  try {
    window.localStorage.setItem(APP_SETTINGS_STORAGE_KEY, JSON.stringify(next));
    dispatchLocalStorageChange(APP_SETTINGS_STORAGE_KEY);
  } catch {
    // Ignore storage errors.
  }
}

function readWorkspaceAppSettingsSidebar(): Pick<
  UiSyncState["sidebar"],
  | "showAutomationRunThreads"
  | "showChatsSection"
  | "showGroupsSection"
  | "sidebarProjectSortOrder"
  | "sidebarThreadSortOrder"
  | "sidebarThreadAttentionFirst"
  | "railItemOrder"
  | "hiddenRailItems"
  | "railShortcuts"
  | "learnAutomationIds"
> {
  const stored = readJsonRecord(APP_SETTINGS_STORAGE_KEY);
  const projectSort = stored.sidebarProjectSortOrder;
  const threadSort = stored.sidebarThreadSortOrder;
  return {
    showAutomationRunThreads: stored.showAutomationRunThreads === true,
    showChatsSection: stored.showChatsSection !== false,
    showGroupsSection: stored.showGroupsSection !== false,
    sidebarProjectSortOrder:
      projectSort === "updated_at" || projectSort === "created_at" || projectSort === "manual"
        ? projectSort
        : "manual",
    sidebarThreadSortOrder:
      threadSort === "updated_at" || threadSort === "created_at" ? threadSort : "created_at",
    sidebarThreadAttentionFirst: stored.sidebarThreadAttentionFirst === true,
    railItemOrder: Array.isArray(stored.railItemOrder)
      ? stored.railItemOrder.filter((v): v is string => typeof v === "string")
      : [],
    hiddenRailItems: Array.isArray(stored.hiddenRailItems)
      ? stored.hiddenRailItems.filter((v): v is string => typeof v === "string")
      : [],
    railShortcuts: Array.isArray(stored.railShortcuts)
      ? stored.railShortcuts.filter((v): v is string => typeof v === "string")
      : [],
    learnAutomationIds: Array.isArray(stored.learnAutomationIds)
      ? stored.learnAutomationIds.filter((v): v is string => typeof v === "string")
      : [],
  };
}

function buildLocalSeedSnapshot(clientId: string): UiSyncSeedInput {
  const appState = useStore.getState();
  const sidebarUi = readSidebarUiState();
  const appSidebarSettings = readWorkspaceAppSettingsSidebar();
  const composerState = useComposerDraftStore.getState();

  const expandedProjectCwds = appState.projects
    .filter((p) => p.expanded)
    .map((p) => projectCwdKey(p.cwd));
  const projectOrderCwds = appState.projects.map((p) => projectCwdKey(p.cwd));
  const projectNamesByCwd: Record<string, string> = {};
  const projectAppearanceByCwd: Record<string, unknown> = {};
  for (const project of appState.projects) {
    const key = projectCwdKey(project.cwd);
    if (project.localName?.trim()) projectNamesByCwd[key] = project.localName.trim();
    if (project.appearance) projectAppearanceByCwd[key] = project.appearance;
  }

  const lastVisitedAtByThreadId: Record<string, string> = {};
  for (const [threadId, shell] of Object.entries(appState.threadShellById ?? {})) {
    if (shell?.lastVisitedAt) {
      lastVisitedAtByThreadId[threadId] = shell.lastVisitedAt;
    }
  }

  const draftPromptByThreadId: Record<
    string,
    { readonly text: string; readonly updatedAt: string; readonly editorClientId: string }
  > = {};
  const queuedTurnsByThreadId: Record<
    string,
    ReadonlyArray<{
      readonly id: string;
      readonly text: string;
      readonly createdAt: string;
      readonly ownerClientId: string;
    }>
  > = {};
  const nowIso = new Date().toISOString();
  for (const [scopedThreadId, draft] of Object.entries(composerState.draftsByThreadId)) {
    if (!draft) continue;
    if (draft.prompt.length > 0) {
      draftPromptByThreadId[scopedThreadId] = {
        text: draft.prompt,
        updatedAt: nowIso,
        editorClientId: clientId,
      };
    }
    if (draft.queuedTurns.length > 0) {
      queuedTurnsByThreadId[scopedThreadId] = draft.queuedTurns.map((turn) => ({
        id: turn.id,
        text: getQueuedTurnText(turn),
        createdAt: turn.createdAt,
        ownerClientId: clientId,
      }));
    }
  }

  const draftThreadsByThreadId: Record<
    string,
    {
      readonly projectId: string;
      readonly createdAt: string;
      readonly envMode: string;
      readonly branch: string | null;
      readonly worktreePath: string | null;
      readonly title: string | null;
    }
  > = {};
  for (const [scopedThreadId, draftThread] of Object.entries(
    composerState.draftThreadsByThreadId,
  )) {
    if (!draftThread) continue;
    draftThreadsByThreadId[scopedThreadId] = {
      projectId: draftThread.projectId,
      createdAt: draftThread.createdAt,
      envMode: draftThread.envMode,
      branch: draftThread.branch,
      worktreePath: draftThread.worktreePath,
      title: null,
    };
  }

  return {
    clientId,
    projects: {
      expandedProjectCwds,
      projectOrderCwds,
      projectNamesByCwd,
      projectAppearanceByCwd,
      remoteCollapsedKeys: readStringArrayStorage(REMOTE_COLLAPSED_STORAGE_KEY),
    },
    threads: {
      nestedOpenThreadIds: [...useNestedThreadsStore.getState().openThreadIds],
      pinnedProjectIds: [...usePinnedProjectsStore.getState().pinnedProjectIds],
      pinnedThreadIds: [...usePinnedThreadsStore.getState().pinnedThreadIds],
      pinnedProjectAgentIds: [...usePinnedProjectAgentsStore.getState().pinnedProjectAgentIds],
      lastVisitedAtByThreadId,
      dismissedThreadStatusKeyByThreadId: { ...sidebarUi.dismissedThreadStatusKeyByThreadId },
      projectThreadListExtraPagesByCwd: { ...sidebarUi.projectThreadListExtraPagesByCwd },
      chatSectionExpanded: sidebarUi.chatSectionExpanded,
      chatThreadListExtraPages: sidebarUi.chatThreadListExtraPages,
    },
    sidebar: {
      ...appSidebarSettings,
      activityViewEnabled: sidebarUi.activityViewEnabled,
      activityScope: sidebarUi.activityScope,
      activityGroupMode: sidebarUi.activityGroupMode,
      activeSpaceId: useSpacesUiStore.getState().activeSpaceId,
    },
    appearance: {
      themeMode: readCurrentThemeMode(),
      themePackId: null,
    },
    drafts: {
      draftPromptByThreadId,
      draftThreadsByThreadId,
      queuedTurnsByThreadId,
    },
  };
}

function applyProjectsStateToStore(projectsState: UiSyncState["projects"]): void {
  const expandedSet = new Set(projectsState.expandedProjectCwds);
  const orderMap = new Map<string, number>();
  projectsState.projectOrderCwds.forEach((cwd, idx) => orderMap.set(cwd, idx));

  useStore.setState((state) => {
    if (state.projects.length === 0) return state;
    let changed = false;
    const mapped = state.projects.map((project) => {
      const key = projectCwdKey(project.cwd);
      const nextExpanded = expandedSet.has(key);
      const nextLocalName = projectsState.projectNamesByCwd[key] ?? null;
      const nextName = nextLocalName ?? project.remoteName;
      const rawAppearance = projectsState.projectAppearanceByCwd[key];
      const nextAppearance = rawAppearance ? parseProjectAppearance(rawAppearance) : null;
      if (
        project.expanded === nextExpanded &&
        (project.localName ?? null) === nextLocalName &&
        project.name === nextName &&
        JSON.stringify(project.appearance ?? null) === JSON.stringify(nextAppearance ?? null)
      ) {
        return project;
      }
      changed = true;
      return {
        ...project,
        expanded: nextExpanded,
        name: nextName,
        localName: nextLocalName,
        appearance: nextAppearance,
      };
    });

    if (orderMap.size > 0) {
      const sorted = [...mapped].toSorted((a, b) => {
        const ai = orderMap.get(projectCwdKey(a.cwd)) ?? Number.MAX_SAFE_INTEGER;
        const bi = orderMap.get(projectCwdKey(b.cwd)) ?? Number.MAX_SAFE_INTEGER;
        return ai - bi;
      });
      if (sorted.some((p, idx) => p.id !== mapped[idx]?.id)) {
        changed = true;
        rememberProjectState(sorted);
        return { ...state, projects: sorted };
      }
    }

    if (!changed) return state;
    rememberProjectState(mapped);
    return { ...state, projects: mapped };
  });

  persistAppStateNow(useStore.getState());
  writeRemoteCollapsedKeys(projectsState.remoteCollapsedKeys);
}

function applySnapshotToLocalStores(state: UiSyncState, selfClientId: string): void {
  withRemoteSyncGuard(() => {
    applyProjectsStateToStore(state.projects);

    // Nested sessions open/closed
    useNestedThreadsStore.setState({ openThreadIds: [...state.threads.nestedOpenThreadIds] });

    // Pins
    const validPinnedProjects = state.threads.pinnedProjectIds
      .map((id) => parseScopedProjectId(id))
      .filter((id): id is ScopedProjectId => id !== null);
    usePinnedProjectsStore.setState({ pinnedProjectIds: validPinnedProjects });

    const validPinnedThreads = state.threads.pinnedThreadIds
      .map((id) => parseScopedThreadId(id))
      .filter((id): id is ScopedThreadId => id !== null);
    usePinnedThreadsStore.setState({ pinnedThreadIds: validPinnedThreads });

    usePinnedProjectAgentsStore.setState({
      pinnedProjectAgentIds: [...state.threads.pinnedProjectAgentIds] as ProjectId[],
    });

    // Read / unread timestamps (`lastVisitedAt`)
    const visitedEntries = Object.entries(state.threads.lastVisitedAtByThreadId);
    if (visitedEntries.length > 0) {
      useStore.setState((appState) => {
        let changed = false;
        const nextShellById = { ...appState.threadShellById };
        for (const [threadId, visitedAt] of visitedEntries) {
          const shell = nextShellById[threadId as ThreadId];
          if (!shell || shell.lastVisitedAt === visitedAt) continue;
          nextShellById[threadId as ThreadId] = { ...shell, lastVisitedAt: visitedAt };
          changed = true;
        }
        return changed ? { ...appState, threadShellById: nextShellById } : appState;
      });
    }

    // Sidebar UI state (paging, dismissed badges, activity view)
    const currentSidebarUi = readSidebarUiState();
    applyExternalSidebarUiState({
      ...currentSidebarUi,
      chatSectionExpanded: state.threads.chatSectionExpanded,
      chatThreadListExtraPages: state.threads.chatThreadListExtraPages,
      projectThreadListExtraPagesByCwd: { ...state.threads.projectThreadListExtraPagesByCwd },
      dismissedThreadStatusKeyByThreadId: { ...state.threads.dismissedThreadStatusKeyByThreadId },
      activityViewEnabled: state.sidebar.activityViewEnabled,
      activityScope: state.sidebar.activityScope as typeof currentSidebarUi.activityScope,
      activityGroupMode: state.sidebar.activityGroupMode,
    });

    // Active Space
    const spacesState = useSpacesUiStore.getState();
    const targetSpaceId = (state.sidebar.activeSpaceId ?? null) as SpaceId | null;
    if (spacesState.activeSpaceId !== targetSpaceId) {
      spacesState.setActiveSpaceId(targetSpaceId);
    }

    // Workspace-scoped appSettings (automation visibility, sort orders, rail order/hidden)
    patchWorkspaceAppSettingsLocal(state.sidebar);

    // Synced theme mode (keep font size / density / sidebar width per-device)
    if (state.appearance.themeMode) {
      applyExternalThemeMode(state.appearance.themeMode);
    }

    // Composer drafts, draft threads, and remote queued turns visibility
    const composer = useComposerDraftStore.getState();
    for (const [scopedId, draftThread] of Object.entries(state.drafts.draftThreadsByThreadId)) {
      const parsedScoped = parseScopedThreadId(scopedId);
      if (!parsedScoped) continue;
      if (!composer.draftThreadsByThreadId[parsedScoped]) {
        composer.setDraftThreadContext(parsedScoped, {
          projectId: draftThread.projectId as ProjectId,
          createdAt: draftThread.createdAt,
          envMode: draftThread.envMode as DraftThreadEnvMode,
          branch: draftThread.branch,
          worktreePath: draftThread.worktreePath,
          ...(draftThread.title ? { title: draftThread.title } : {}),
        });
      }
    }
    for (const [scopedId, promptEntry] of Object.entries(state.drafts.draftPromptByThreadId)) {
      const parsedScoped = parseScopedThreadId(scopedId);
      if (!parsedScoped) continue;
      const existingPrompt = composer.draftsByThreadId[parsedScoped]?.prompt ?? "";
      if (existingPrompt !== promptEntry.text) {
        composer.setPrompt(parsedScoped, promptEntry.text);
      }
      if (promptEntry.editorClientId !== selfClientId) {
        useUiSyncPresenceStore.getState().setRemoteDraftEditor(scopedId, {
          editorClientId: promptEntry.editorClientId,
          updatedAt: promptEntry.updatedAt,
        });
      }
    }
  });
}

function applyRemoteOpsToLocalStores(
  ops: readonly UiSyncOp[],
  originClientId: string,
  selfClientId: string,
): void {
  withRemoteSyncGuard(() => {
    for (const op of ops) {
      switch (op.kind) {
        case "projects.setExpanded": {
          useStore.setState((state) => {
            let changed = false;
            const projects = state.projects.map((p) => {
              if (projectCwdKey(p.cwd) !== op.cwd || p.expanded === op.expanded) return p;
              changed = true;
              return { ...p, expanded: op.expanded };
            });
            if (!changed) return state;
            rememberProjectState(projects);
            return { ...state, projects };
          });
          persistAppStateNow(useStore.getState());
          break;
        }
        case "projects.setAllExpanded": {
          const expandedSet = new Set(op.expandedProjectCwds);
          useStore.setState((state) => {
            let changed = false;
            const projects = state.projects.map((p) => {
              const nextExpanded = expandedSet.has(projectCwdKey(p.cwd));
              if (p.expanded === nextExpanded) return p;
              changed = true;
              return { ...p, expanded: nextExpanded };
            });
            if (!changed) return state;
            rememberProjectState(projects);
            return { ...state, projects };
          });
          persistAppStateNow(useStore.getState());
          break;
        }
        case "projects.setOrder": {
          const orderMap = new Map<string, number>();
          op.projectOrderCwds.forEach((cwd, idx) => orderMap.set(cwd, idx));
          useStore.setState((state) => {
            const sorted = [...state.projects].toSorted((a, b) => {
              const ai = orderMap.get(projectCwdKey(a.cwd)) ?? Number.MAX_SAFE_INTEGER;
              const bi = orderMap.get(projectCwdKey(b.cwd)) ?? Number.MAX_SAFE_INTEGER;
              return ai - bi;
            });
            if (sorted.every((p, idx) => p.id === state.projects[idx]?.id)) return state;
            rememberProjectState(sorted);
            return { ...state, projects: sorted };
          });
          persistAppStateNow(useStore.getState());
          break;
        }
        case "projects.setName": {
          useStore.setState((state) => {
            const nextNameValue = op.name?.trim() || null;
            let changed = false;
            const projects = state.projects.map((p) => {
              const displayName = nextNameValue ?? p.remoteName;
              if (
                projectCwdKey(p.cwd) !== op.cwd ||
                (p.localName === nextNameValue && p.name === displayName)
              ) {
                return p;
              }
              changed = true;
              return { ...p, localName: nextNameValue, name: displayName };
            });
            if (!changed) return state;
            rememberProjectState(projects);
            return { ...state, projects };
          });
          persistAppStateNow(useStore.getState());
          break;
        }
        case "projects.setAppearance": {
          const parsed = op.appearance ? parseProjectAppearance(op.appearance) : null;
          useStore.setState((state) => {
            let changed = false;
            const projects = state.projects.map((p) => {
              if (projectCwdKey(p.cwd) !== op.cwd) return p;
              changed = true;
              return { ...p, appearance: parsed };
            });
            if (!changed) return state;
            rememberProjectState(projects);
            return { ...state, projects };
          });
          persistAppStateNow(useStore.getState());
          break;
        }
        case "projects.setRemoteCollapsed": {
          const current = readStringArrayStorage(REMOTE_COLLAPSED_STORAGE_KEY);
          const filtered = current.filter((k) => k !== op.key);
          writeRemoteCollapsedKeys(op.collapsed ? [...filtered, op.key] : filtered);
          break;
        }
        case "projects.setRemoteCollapsedAll": {
          writeRemoteCollapsedKeys(op.remoteCollapsedKeys);
          break;
        }
        case "threads.setNestedOpen": {
          useNestedThreadsStore.setState((state) => {
            const filtered = state.openThreadIds.filter((id) => id !== op.scopedThreadId);
            return {
              openThreadIds: op.open ? [...filtered, op.scopedThreadId] : filtered,
            };
          });
          break;
        }
        case "threads.setNestedOpenAll": {
          useNestedThreadsStore.setState({ openThreadIds: [...op.nestedOpenThreadIds] });
          break;
        }
        case "threads.setPinnedProjects": {
          const valid = op.pinnedProjectIds
            .map((id) => parseScopedProjectId(id))
            .filter((id): id is ScopedProjectId => id !== null);
          usePinnedProjectsStore.setState({ pinnedProjectIds: valid });
          break;
        }
        case "threads.setPinnedThreads": {
          const valid = op.pinnedThreadIds
            .map((id) => parseScopedThreadId(id))
            .filter((id): id is ScopedThreadId => id !== null);
          usePinnedThreadsStore.setState({ pinnedThreadIds: valid });
          break;
        }
        case "threads.setPinnedProjectAgents": {
          usePinnedProjectAgentsStore.setState({
            pinnedProjectAgentIds: [...op.pinnedProjectAgentIds] as ProjectId[],
          });
          break;
        }
        case "threads.markVisited": {
          useStore.getState().markThreadVisited(op.threadId as ThreadId, op.visitedAt);
          break;
        }
        case "threads.markUnread": {
          useStore.setState((state) => {
            const shell = state.threadShellById?.[op.threadId as ThreadId];
            if (!shell || !state.threadShellById) return state;
            return {
              ...state,
              threadShellById: {
                ...state.threadShellById,
                [op.threadId]: { ...shell, lastVisitedAt: op.visitedAt },
              },
            };
          });
          break;
        }
        case "threads.setDismissedStatus": {
          const ui = readSidebarUiState();
          const next = { ...ui.dismissedThreadStatusKeyByThreadId };
          if (op.statusKey) next[op.threadId] = op.statusKey;
          else delete next[op.threadId];
          applyExternalSidebarUiState({ ...ui, dismissedThreadStatusKeyByThreadId: next });
          break;
        }
        case "threads.setDismissedStatusAll": {
          const ui = readSidebarUiState();
          applyExternalSidebarUiState({
            ...ui,
            dismissedThreadStatusKeyByThreadId: { ...op.dismissedThreadStatusKeyByThreadId },
          });
          break;
        }
        case "threads.setProjectExtraPages": {
          const ui = readSidebarUiState();
          const next = { ...ui.projectThreadListExtraPagesByCwd };
          if (op.extraPages > 0) next[op.cwd] = op.extraPages;
          else delete next[op.cwd];
          applyExternalSidebarUiState({ ...ui, projectThreadListExtraPagesByCwd: next });
          break;
        }
        case "threads.setChatSection": {
          const ui = readSidebarUiState();
          applyExternalSidebarUiState({
            ...ui,
            ...(op.expanded !== undefined ? { chatSectionExpanded: op.expanded } : {}),
            ...(op.extraPages !== undefined ? { chatThreadListExtraPages: op.extraPages } : {}),
          });
          break;
        }
        case "sidebar.patch": {
          patchWorkspaceAppSettingsLocal(op.patch);
          const ui = readSidebarUiState();
          const hasSidebarUiPatch =
            op.patch.activityViewEnabled !== undefined ||
            op.patch.activityScope !== undefined ||
            op.patch.activityGroupMode !== undefined;
          if (hasSidebarUiPatch) {
            applyExternalSidebarUiState({
              ...ui,
              ...(op.patch.activityViewEnabled !== undefined
                ? { activityViewEnabled: op.patch.activityViewEnabled }
                : {}),
              ...(op.patch.activityScope !== undefined
                ? { activityScope: op.patch.activityScope as typeof ui.activityScope }
                : {}),
              ...(op.patch.activityGroupMode !== undefined
                ? { activityGroupMode: op.patch.activityGroupMode }
                : {}),
            });
          }
          if (op.patch.activeSpaceId !== undefined) {
            useSpacesUiStore
              .getState()
              .setActiveSpaceId((op.patch.activeSpaceId ?? null) as SpaceId | null);
          }
          break;
        }
        case "appearance.patch": {
          if (op.patch.themeMode) {
            applyExternalThemeMode(op.patch.themeMode);
          }
          break;
        }
        case "drafts.setPrompt": {
          const parsedScoped = parseScopedThreadId(op.scopedThreadId);
          if (!parsedScoped) break;
          useComposerDraftStore.getState().setPrompt(parsedScoped, op.text);
          useUiSyncPresenceStore
            .getState()
            .setRemoteDraftEditor(
              op.scopedThreadId,
              op.text.length > 0 && originClientId !== selfClientId
                ? { editorClientId: originClientId, updatedAt: op.updatedAt }
                : null,
            );
          break;
        }
        case "drafts.upsertDraftThread": {
          const parsedScoped = parseScopedThreadId(op.scopedThreadId);
          if (!parsedScoped) break;
          if (op.draftThread === null) {
            useComposerDraftStore.getState().clearDraftThread(parsedScoped);
          } else {
            useComposerDraftStore.getState().setDraftThreadContext(parsedScoped, {
              projectId: op.draftThread.projectId as ProjectId,
              createdAt: op.draftThread.createdAt,
              envMode: op.draftThread.envMode as DraftThreadEnvMode,
              branch: op.draftThread.branch,
              worktreePath: op.draftThread.worktreePath,
              ...(op.draftThread.title ? { title: op.draftThread.title } : {}),
            });
          }
          break;
        }
        case "drafts.setQueuedTurns":
          // The coordinator keeps the server's queues and sorts out whose they are.
          break;
      }
    }
  });
}

let activeController: {
  readonly stop: () => void;
  readonly publishRoutePresence: (input: {
    readonly activeRoute: string;
    readonly activeThreadId: string | null;
  }) => void;
} | null = null;

export function startUiSyncCoordinator(): {
  readonly stop: () => void;
  readonly publishRoutePresence: (input: {
    readonly activeRoute: string;
    readonly activeThreadId: string | null;
  }) => void;
} {
  if (activeController) return activeController;
  const api = readLocalNativeApi();
  const uiSyncApi = api?.uiSync;
  if (!uiSyncApi) {
    return {
      stop: () => undefined,
      publishRoutePresence: () => undefined,
    };
  }

  const selfClientId = useUiSyncPresenceStore.getState().selfClientId;
  const deviceMeta = detectLocalDeviceMetadata();
  let disposed = false;
  let hasInitialSnapshot = false;
  let lastRoute = "/";
  let lastActiveThreadId: string | null = null;
  let typingThreadId: string | null = null;
  let typingClearTimer: number | null = null;
  const pendingDraftPromptTimers = new Map<string, number>();

  const sendOps = (ops: readonly UiSyncOp[]) => {
    if (disposed || ops.length === 0 || !hasInitialSnapshot || isApplyingRemoteUiSync()) return;
    void uiSyncApi.applyOps({ clientId: selfClientId, ops }).catch(() => undefined);
  };

  const pushPresence = () => {
    if (disposed || !hasInitialSnapshot) return;
    void uiSyncApi
      .updatePresence({
        clientId: selfClientId,
        deviceLabel: deviceMeta.deviceLabel,
        deviceType: deviceMeta.deviceType,
        isPwa: deviceMeta.isPwa,
        activeThreadId: lastActiveThreadId,
        activeRoute: lastRoute,
        typingInThreadId: typingThreadId,
      })
      .catch(() => undefined);
  };

  // Remember last known snapshots for granular diffing.
  let prevProjectKey = "";
  let prevVisitedById: Record<string, string> = {};
  let prevSidebarUi = readSidebarUiState();
  let prevAppSidebar = readWorkspaceAppSettingsSidebar();
  let prevRemoteCollapsed = readStringArrayStorage(REMOTE_COLLAPSED_STORAGE_KEY);
  let prevThemeMode = readCurrentThemeMode();
  let prevPromptByThread = new Map<string, string>();
  let prevDraftThreadsKey = new Map<string, string>();
  let prevQueuedTurnsKey = new Map<string, string>();

  const captureLocalBaselines = () => {
    const appState = useStore.getState();
    prevProjectKey = JSON.stringify(
      appState.projects.map((p) => [
        projectCwdKey(p.cwd),
        p.expanded,
        p.localName ?? null,
        p.appearance ?? null,
      ]),
    );
    const visited: Record<string, string> = {};
    for (const [id, shell] of Object.entries(appState.threadShellById ?? {})) {
      if (shell?.lastVisitedAt) visited[id] = shell.lastVisitedAt;
    }
    prevVisitedById = visited;
    prevSidebarUi = readSidebarUiState();
    prevAppSidebar = readWorkspaceAppSettingsSidebar();
    prevRemoteCollapsed = readStringArrayStorage(REMOTE_COLLAPSED_STORAGE_KEY);
    prevThemeMode = readCurrentThemeMode();
    const composer = useComposerDraftStore.getState();
    prevPromptByThread = new Map(
      Object.entries(composer.draftsByThreadId).map(([id, d]) => [id, d?.prompt ?? ""]),
    );
    prevDraftThreadsKey = new Map(
      Object.entries(composer.draftThreadsByThreadId).map(([id, d]) => [id, JSON.stringify(d)]),
    );
    prevQueuedTurnsKey = new Map(
      Object.entries(composer.draftsByThreadId).map(([id, d]) => [
        id,
        JSON.stringify(d?.queuedTurns.map((t) => [t.id, getQueuedTurnText(t)]) ?? []),
      ]),
    );
  };

  captureLocalBaselines();

  const queuedTurnsOp = (scopedThreadId: string): UiSyncOp => ({
    kind: "drafts.setQueuedTurns",
    scopedThreadId,
    turns: (
      useComposerDraftStore.getState().draftsByThreadId[scopedThreadId as ScopedThreadId]
        ?.queuedTurns ?? []
    ).map((turn) => ({
      id: turn.id,
      text: getQueuedTurnText(turn),
      createdAt: turn.createdAt,
      ownerClientId: selfClientId,
    })),
  });

  let serverQueuedTurns: UiSyncState["drafts"]["queuedTurnsByThreadId"] = {};
  let firstSeenAt: ReadonlyMap<string, string> | null = null;

  /**
   * Shows what other devices queued, and corrects the server's copy of this device's queue. Runs
   * again when a device comes or goes, because that decides whose message a queued one is.
   */
  const applyServerQueuedTurns = () => {
    const { presences } = useUiSyncPresenceStore.getState();
    firstSeenAt ??= new Map(presences.map((p) => [p.clientId, p.updatedAt]));
    const localIdsByThreadId = new Map(
      Object.entries(useComposerDraftStore.getState().draftsByThreadId).map(([id, draft]) => [
        id,
        new Set(draft?.queuedTurns.map((turn) => turn.id)),
      ]),
    );
    const { foreign, staleThreadIds } = reconcileQueuedTurns({
      server: serverQueuedTurns,
      localIdsByThreadId,
      presences,
      firstSeenAt,
      selfClientId,
      isEarlierSelf: isEarlierUiSyncClientId,
    });
    useUiSyncPresenceStore.getState().setAllRemoteQueuedTurns(foreign);
    sendOps(staleThreadIds.map(queuedTurnsOp));
  };

  const handleStreamEvent = (event: UiSyncStreamEvent) => {
    if (disposed) return;
    if (event.type === "presenceUpdated") {
      useUiSyncPresenceStore.getState().setPresences(event.presences);
      if (hasInitialSnapshot) applyServerQueuedTurns();
      return;
    }
    if (event.type === "snapshot") {
      useUiSyncPresenceStore.getState().setPresences(event.presences);
      if (!event.state.seeded && isElectron) {
        // Desktop host seeds the initial canonical state from its existing localStorage.
        hasInitialSnapshot = true;
        useUiSyncPresenceStore.getState().setSynced(true);
        void uiSyncApi
          .seedIfEmpty(buildLocalSeedSnapshot(selfClientId))
          .then((seeded) => {
            if (disposed) return;
            useUiSyncPresenceStore.getState().setPresences(seeded.presences);
          })
          .catch(() => undefined);
      } else {
        if (event.state.seeded) {
          applySnapshotToLocalStores(event.state, selfClientId);
          captureLocalBaselines();
        }
        hasInitialSnapshot = true;
        useUiSyncPresenceStore.getState().setSynced(true);
        // A state from before lessons were synced: the device that has some shares them.
        const lessons = prevAppSidebar.learnAutomationIds ?? [];
        if (event.state.sidebar.learnAutomationIds === undefined && lessons.length > 0) {
          sendOps([{ kind: "sidebar.patch", patch: { learnAutomationIds: lessons } }]);
        }
        serverQueuedTurns = event.state.drafts.queuedTurnsByThreadId;
        applyServerQueuedTurns();
      }
      pushPresence();
      return;
    }
    if (event.type === "opsApplied") {
      const queueOps = event.ops.filter((op) => op.kind === "drafts.setQueuedTurns");
      for (const op of queueOps) {
        serverQueuedTurns = { ...serverQueuedTurns, [op.scopedThreadId]: op.turns };
      }
      if (event.originClientId !== selfClientId) {
        applyRemoteOpsToLocalStores(event.ops, event.originClientId, selfClientId);
        captureLocalBaselines();
      }
      if (queueOps.length > 0 && hasInitialSnapshot) applyServerQueuedTurns();
    }
  };

  const unsubscribeStream = uiSyncApi.onEvent(handleStreamEvent);

  // 1. Main app store: project expand/order/rename/appearance + thread visited/unread
  const unsubStore = useStore.subscribe((state, prevState) => {
    if (isApplyingRemoteUiSync() || !hasInitialSnapshot || !state.threadsHydrated) return;
    const ops: UiSyncOp[] = [];
    if (state.projects !== prevState.projects) {
      const nextProjectKey = JSON.stringify(
        state.projects.map((p) => [
          projectCwdKey(p.cwd),
          p.expanded,
          p.localName ?? null,
          p.appearance ?? null,
        ]),
      );
      if (nextProjectKey !== prevProjectKey) {
        prevProjectKey = nextProjectKey;
        const prevByCwd = new Map(prevState.projects.map((p) => [projectCwdKey(p.cwd), p]));
        const changedExpands: Array<{ cwd: string; expanded: boolean }> = [];
        for (const p of state.projects) {
          const cwd = projectCwdKey(p.cwd);
          const prev = prevByCwd.get(cwd);
          if (!prev) continue;
          if (prev.expanded !== p.expanded) {
            changedExpands.push({ cwd, expanded: p.expanded });
          }
          if ((prev.localName ?? null) !== (p.localName ?? null)) {
            ops.push({ kind: "projects.setName", cwd, name: p.localName ?? null });
          }
          if (JSON.stringify(prev.appearance ?? null) !== JSON.stringify(p.appearance ?? null)) {
            ops.push({ kind: "projects.setAppearance", cwd, appearance: p.appearance ?? null });
          }
        }
        if (changedExpands.length === 1) {
          ops.push({
            kind: "projects.setExpanded",
            cwd: changedExpands[0]!.cwd,
            expanded: changedExpands[0]!.expanded,
          });
        } else if (changedExpands.length > 1) {
          ops.push({
            kind: "projects.setAllExpanded",
            expandedProjectCwds: state.projects
              .filter((p) => p.expanded)
              .map((p) => projectCwdKey(p.cwd)),
          });
        }
        const prevOrder = prevState.projects.map((p) => projectCwdKey(p.cwd));
        const nextOrder = state.projects.map((p) => projectCwdKey(p.cwd));
        if (
          prevOrder.length === nextOrder.length &&
          prevOrder.some((cwd, idx) => cwd !== nextOrder[idx])
        ) {
          ops.push({ kind: "projects.setOrder", projectOrderCwds: nextOrder });
        }
      }
    }

    if (state.threadShellById !== prevState.threadShellById) {
      for (const [threadId, shell] of Object.entries(state.threadShellById ?? {})) {
        const nextVisited = shell?.lastVisitedAt;
        if (!nextVisited || prevVisitedById[threadId] === nextVisited) continue;
        const prevVisited = prevVisitedById[threadId];
        prevVisitedById[threadId] = nextVisited;
        const prevMs = prevVisited ? Date.parse(prevVisited) : Number.NaN;
        const nextMs = Date.parse(nextVisited);
        if (!Number.isNaN(prevMs) && !Number.isNaN(nextMs) && nextMs < prevMs) {
          ops.push({ kind: "threads.markUnread", threadId, visitedAt: nextVisited });
        } else {
          ops.push({ kind: "threads.markVisited", threadId, visitedAt: nextVisited });
        }
      }
    }

    if (ops.length > 0) sendOps(ops);
  });

  // 2. Nested sessions open/closed
  const unsubNested = useNestedThreadsStore.subscribe((state, prevState) => {
    if (isApplyingRemoteUiSync() || !hasInitialSnapshot) return;
    if (state.openThreadIds === prevState.openThreadIds) return;
    const prevSet = new Set(prevState.openThreadIds);
    const nextSet = new Set(state.openThreadIds);
    const ops: UiSyncOp[] = [];
    for (const id of nextSet) {
      if (!prevSet.has(id))
        ops.push({ kind: "threads.setNestedOpen", scopedThreadId: id, open: true });
    }
    for (const id of prevSet) {
      if (!nextSet.has(id))
        ops.push({ kind: "threads.setNestedOpen", scopedThreadId: id, open: false });
    }
    if (ops.length > 0) sendOps(ops);
  });

  // 3. Pinned projects / threads / project agents
  const unsubPinnedProjects = usePinnedProjectsStore.subscribe((state, prev) => {
    if (isApplyingRemoteUiSync() || !hasInitialSnapshot) return;
    if (JSON.stringify(state.pinnedProjectIds) === JSON.stringify(prev.pinnedProjectIds)) return;
    sendOps([{ kind: "threads.setPinnedProjects", pinnedProjectIds: [...state.pinnedProjectIds] }]);
  });
  const unsubPinnedThreads = usePinnedThreadsStore.subscribe((state, prev) => {
    if (isApplyingRemoteUiSync() || !hasInitialSnapshot) return;
    if (JSON.stringify(state.pinnedThreadIds) === JSON.stringify(prev.pinnedThreadIds)) return;
    sendOps([{ kind: "threads.setPinnedThreads", pinnedThreadIds: [...state.pinnedThreadIds] }]);
  });
  const unsubPinnedAgents = usePinnedProjectAgentsStore.subscribe((state, prev) => {
    if (isApplyingRemoteUiSync() || !hasInitialSnapshot) return;
    if (JSON.stringify(state.pinnedProjectAgentIds) === JSON.stringify(prev.pinnedProjectAgentIds))
      return;
    sendOps([
      {
        kind: "threads.setPinnedProjectAgents",
        pinnedProjectAgentIds: [...state.pinnedProjectAgentIds],
      },
    ]);
  });

  // 4. Active Space
  const unsubSpaces = useSpacesUiStore.subscribe((state, prev) => {
    if (isApplyingRemoteUiSync() || !hasInitialSnapshot) return;
    if (state.activeSpaceId === prev.activeSpaceId) return;
    sendOps([{ kind: "sidebar.patch", patch: { activeSpaceId: state.activeSpaceId } }]);
  });

  // 5. Sidebar UI state writes (paging, dismissed dots, activity view)
  const unsubSidebarUi = subscribeSidebarUiStateWrites(() => {
    if (isApplyingRemoteUiSync() || !hasInitialSnapshot) return;
    const next = readSidebarUiState();
    const ops: UiSyncOp[] = [];
    if (
      next.chatSectionExpanded !== prevSidebarUi.chatSectionExpanded ||
      next.chatThreadListExtraPages !== prevSidebarUi.chatThreadListExtraPages
    ) {
      ops.push({
        kind: "threads.setChatSection",
        expanded: next.chatSectionExpanded,
        extraPages: next.chatThreadListExtraPages,
      });
    }
    const allCwds = new Set([
      ...Object.keys(prevSidebarUi.projectThreadListExtraPagesByCwd),
      ...Object.keys(next.projectThreadListExtraPagesByCwd),
    ]);
    for (const cwd of allCwds) {
      const prevPages = prevSidebarUi.projectThreadListExtraPagesByCwd[cwd] ?? 0;
      const nextPages = next.projectThreadListExtraPagesByCwd[cwd] ?? 0;
      if (prevPages !== nextPages) {
        ops.push({ kind: "threads.setProjectExtraPages", cwd, extraPages: nextPages });
      }
    }
    if (
      JSON.stringify(next.dismissedThreadStatusKeyByThreadId) !==
      JSON.stringify(prevSidebarUi.dismissedThreadStatusKeyByThreadId)
    ) {
      ops.push({
        kind: "threads.setDismissedStatusAll",
        dismissedThreadStatusKeyByThreadId: { ...next.dismissedThreadStatusKeyByThreadId },
      });
    }
    if (
      next.activityViewEnabled !== prevSidebarUi.activityViewEnabled ||
      next.activityScope !== prevSidebarUi.activityScope ||
      next.activityGroupMode !== prevSidebarUi.activityGroupMode
    ) {
      ops.push({
        kind: "sidebar.patch",
        patch: {
          activityViewEnabled: next.activityViewEnabled,
          activityScope: next.activityScope,
          activityGroupMode: next.activityGroupMode,
        },
      });
    }
    prevSidebarUi = next;
    if (ops.length > 0) sendOps(ops);
  });

  // 6. LocalStorage-backed workspace settings & remote collapsed keys
  const handleLocalStorageChange = (event: Event) => {
    if (isApplyingRemoteUiSync() || !hasInitialSnapshot) return;
    const key = (event as CustomEvent<{ key?: string }>).detail?.key;
    if (key === APP_SETTINGS_STORAGE_KEY) {
      const next = readWorkspaceAppSettingsSidebar();
      const patch = changedSidebarSettings(prevAppSidebar, next);
      if (patch) {
        prevAppSidebar = next;
        sendOps([{ kind: "sidebar.patch", patch }]);
      }
    } else if (key === REMOTE_COLLAPSED_STORAGE_KEY) {
      const next = readStringArrayStorage(REMOTE_COLLAPSED_STORAGE_KEY);
      if (JSON.stringify(next) !== JSON.stringify(prevRemoteCollapsed)) {
        prevRemoteCollapsed = next;
        sendOps([{ kind: "projects.setRemoteCollapsedAll", remoteCollapsedKeys: next }]);
      }
    }
  };
  if (typeof window !== "undefined") {
    window.addEventListener("saint:local_storage_change", handleLocalStorageChange);
  }

  // 7. Theme mode sync (only themeMode; keep font size & density per device)
  const unsubTheme = subscribeThemeStoreChanges(() => {
    if (isApplyingRemoteUiSync() || !hasInitialSnapshot) return;
    const nextMode = readCurrentThemeMode();
    if (nextMode !== prevThemeMode) {
      prevThemeMode = nextMode;
      sendOps([{ kind: "appearance.patch", patch: { themeMode: nextMode } }]);
    }
  });

  // 8. Composer drafts, draft threads & queued turns (debounced prompt text, immediate draft thread/queue)
  const unsubComposer = useComposerDraftStore.subscribe((state) => {
    if (isApplyingRemoteUiSync() || !hasInitialSnapshot) return;
    const immediateOps: UiSyncOp[] = [];

    // Draft threads created / removed
    const nextDraftThreadIds = new Set(Object.keys(state.draftThreadsByThreadId));
    for (const [scopedId, draftThread] of Object.entries(state.draftThreadsByThreadId)) {
      if (!draftThread) continue;
      const serialized = JSON.stringify(draftThread);
      if (prevDraftThreadsKey.get(scopedId) !== serialized) {
        prevDraftThreadsKey.set(scopedId, serialized);
        immediateOps.push({
          kind: "drafts.upsertDraftThread",
          scopedThreadId: scopedId,
          draftThread: {
            projectId: draftThread.projectId,
            createdAt: draftThread.createdAt,
            envMode: draftThread.envMode,
            branch: draftThread.branch,
            worktreePath: draftThread.worktreePath,
            title: null,
          },
        });
      }
    }
    for (const prevId of [...prevDraftThreadsKey.keys()]) {
      if (!nextDraftThreadIds.has(prevId)) {
        prevDraftThreadsKey.delete(prevId);
        immediateOps.push({
          kind: "drafts.upsertDraftThread",
          scopedThreadId: prevId,
          draftThread: null,
        });
      }
    }

    // Prompts & queued turns
    const allDraftKeys = new Set([
      ...prevPromptByThread.keys(),
      ...prevQueuedTurnsKey.keys(),
      ...Object.keys(state.draftsByThreadId),
    ]);
    for (const scopedId of allDraftKeys) {
      const draft = state.draftsByThreadId[scopedId as ScopedThreadId];
      const nextPrompt = draft?.prompt ?? "";
      const prevPrompt = prevPromptByThread.get(scopedId) ?? "";
      if (nextPrompt !== prevPrompt) {
        prevPromptByThread.set(scopedId, nextPrompt);
        if (nextPrompt.length === 0) {
          prevPromptByThread.delete(scopedId);
        }
        const existingTimer = pendingDraftPromptTimers.get(scopedId);
        if (existingTimer !== undefined) window.clearTimeout(existingTimer);
        // Mark typing presence on this thread briefly.
        if (nextPrompt.length > 0 && lastActiveThreadId) {
          if (typingThreadId !== lastActiveThreadId) {
            typingThreadId = lastActiveThreadId;
            pushPresence();
          }
          if (typingClearTimer !== null) window.clearTimeout(typingClearTimer);
          typingClearTimer = window.setTimeout(() => {
            typingClearTimer = null;
            if (typingThreadId !== null) {
              typingThreadId = null;
              pushPresence();
            }
          }, 3_500);
        }
        const timer = window.setTimeout(() => {
          pendingDraftPromptTimers.delete(scopedId);
          sendOps([
            {
              kind: "drafts.setPrompt",
              scopedThreadId: scopedId,
              text: nextPrompt,
              updatedAt: new Date().toISOString(),
            },
          ]);
        }, DRAFT_SYNC_DEBOUNCE_MS);
        pendingDraftPromptTimers.set(scopedId, timer);
      }

      const nextQueued = draft?.queuedTurns ?? [];
      const nextQueuedKey = JSON.stringify(nextQueued.map((t) => [t.id, getQueuedTurnText(t)]));
      if (queuedTurnsKeyChanged(prevQueuedTurnsKey.get(scopedId), nextQueuedKey)) {
        if (nextQueued.length === 0) prevQueuedTurnsKey.delete(scopedId);
        else prevQueuedTurnsKey.set(scopedId, nextQueuedKey);
        immediateOps.push(queuedTurnsOp(scopedId));
      }
    }

    if (immediateOps.length > 0) sendOps(immediateOps);
  });

  const heartbeatTimer = window.setInterval(pushPresence, PRESENCE_HEARTBEAT_MS);

  activeController = {
    publishRoutePresence: ({ activeRoute, activeThreadId }) => {
      if (lastRoute === activeRoute && lastActiveThreadId === activeThreadId) return;
      lastRoute = activeRoute;
      lastActiveThreadId = activeThreadId;
      typingThreadId = null;
      pushPresence();
    },
    stop: () => {
      disposed = true;
      activeController = null;
      unsubscribeStream();
      unsubStore();
      unsubNested();
      unsubPinnedProjects();
      unsubPinnedThreads();
      unsubPinnedAgents();
      unsubSpaces();
      unsubSidebarUi();
      unsubTheme();
      unsubComposer();
      window.clearInterval(heartbeatTimer);
      if (typingClearTimer !== null) window.clearTimeout(typingClearTimer);
      for (const timer of pendingDraftPromptTimers.values()) window.clearTimeout(timer);
      pendingDraftPromptTimers.clear();
      if (typeof window !== "undefined") {
        window.removeEventListener("saint:local_storage_change", handleLocalStorageChange);
      }
      persistSidebarUiState(readSidebarUiState());
    },
  };

  return activeController;
}
