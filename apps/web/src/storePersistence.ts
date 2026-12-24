// FILE: storePersistence.ts
// Purpose: Persists project-only renderer preferences without depending on the Zustand facade.
// Exports: Persistence I/O plus read-only remembered project UI state.

import { normalizeWorkspaceRootForComparison } from "@saint/shared/threadWorkspace";

import { parseProjectAppearance, type ProjectAppearance } from "./lib/projectAppearance";
import type { AppState } from "./storeState";
import type { Project } from "./types";

export const PERSISTED_STATE_KEY = "saint:renderer-state:v8";
const persistedExpandedProjectCwds = new Set<string>();
const persistedProjectOrderByCwd = new Map<string, number>();
const persistedProjectNamesByCwd = new Map<string, string>();
const persistedProjectAppearanceByCwd = new Map<string, ProjectAppearance>();
let persistedExpandedProjectCwdsDefined = false;

export interface RememberedProjectUiState {
  expandedProjectCount: number;
  isLegacyExpansionPayload: boolean;
  isProjectExpanded: (cwdKey: string) => boolean;
  projectOrderCount: number;
  projectOrderIndexForCwd: (cwdKey: string) => number | undefined;
  projectNameForCwd: (cwdKey: string) => string | undefined;
  projectAppearanceForCwd: (cwdKey: string) => ProjectAppearance | undefined;
}

const rememberedProjectUiState: RememberedProjectUiState = {
  get expandedProjectCount() {
    return persistedExpandedProjectCwds.size;
  },
  get isLegacyExpansionPayload() {
    return persistedExpandedProjectCwdsDefined;
  },
  isProjectExpanded: (cwdKey) => persistedExpandedProjectCwds.has(cwdKey),
  get projectOrderCount() {
    return persistedProjectOrderByCwd.size;
  },
  projectOrderIndexForCwd: (cwdKey) => persistedProjectOrderByCwd.get(cwdKey),
  projectNameForCwd: (cwdKey) => persistedProjectNamesByCwd.get(cwdKey),
  projectAppearanceForCwd: (cwdKey) => persistedProjectAppearanceByCwd.get(cwdKey),
};

/** What a remote host's projects see: nothing remembered, so no local name, order or expansion. */
export const EMPTY_REMEMBERED_PROJECT_UI_STATE: RememberedProjectUiState = {
  expandedProjectCount: 0,
  isLegacyExpansionPayload: false,
  isProjectExpanded: () => false,
  projectOrderCount: 0,
  projectOrderIndexForCwd: () => undefined,
  projectNameForCwd: () => undefined,
  projectAppearanceForCwd: () => undefined,
};

// Icons chosen here for a remote host's projects. Kept per host: the same path can exist on both
// machines, and the host itself stores no icon.
const HOST_PROJECT_APPEARANCE_KEY = "saint:host-project-appearance:v1";
type HostProjectAppearances = Record<string, Record<string, ProjectAppearance>>;
let hostProjectAppearances: HostProjectAppearances | undefined;

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function readHostProjectAppearances(): HostProjectAppearances {
  if (hostProjectAppearances) return hostProjectAppearances;
  const result: HostProjectAppearances = {};
  try {
    const parsed: unknown = JSON.parse(
      window.localStorage.getItem(HOST_PROJECT_APPEARANCE_KEY) ?? "{}",
    );
    for (const [hostId, byCwd] of Object.entries(isRecord(parsed) ? parsed : {})) {
      for (const [cwd, value] of Object.entries(isRecord(byCwd) ? byCwd : {})) {
        const appearance = parseProjectAppearance(value);
        if (appearance) (result[hostId] ??= {})[cwd] = appearance;
      }
    }
  } catch {
    // Unreadable storage: the projects show their default folder.
  }
  hostProjectAppearances = result;
  return result;
}

function writeHostProjectAppearances(next: HostProjectAppearances): void {
  hostProjectAppearances = next;
  try {
    window.localStorage.setItem(HOST_PROJECT_APPEARANCE_KEY, JSON.stringify(next));
  } catch {
    // Storage is full or blocked: the icon lasts until the app restarts.
  }
}

/** What a remote host's store remembers: only the icons chosen for its projects. */
export function rememberedHostProjectUiState(hostId: string): RememberedProjectUiState {
  const byCwd = readHostProjectAppearances()[hostId];
  return byCwd
    ? { ...EMPTY_REMEMBERED_PROJECT_UI_STATE, projectAppearanceForCwd: (cwdKey) => byCwd[cwdKey] }
    : EMPTY_REMEMBERED_PROJECT_UI_STATE;
}

export function rememberHostProjectAppearance(
  hostId: string,
  cwd: string,
  appearance: ProjectAppearance | null,
): void {
  const { [projectCwdKey(cwd)]: _previous, ...rest } = readHostProjectAppearances()[hostId] ?? {};
  writeHostProjectAppearances({
    ...readHostProjectAppearances(),
    [hostId]: appearance ? { ...rest, [projectCwdKey(cwd)]: appearance } : rest,
  });
}

export function forgetHostProjectAppearances(hostId: string): void {
  const { [hostId]: forgotten, ...rest } = readHostProjectAppearances();
  if (forgotten) writeHostProjectAppearances(rest);
}

export function projectCwdKey(cwd: string): string {
  return normalizeWorkspaceRootForComparison(cwd);
}

export function getRememberedProjectUiState(): RememberedProjectUiState {
  return rememberedProjectUiState;
}

function resetRememberedProjectState(): void {
  persistedExpandedProjectCwds.clear();
  persistedProjectOrderByCwd.clear();
  persistedProjectNamesByCwd.clear();
  persistedProjectAppearanceByCwd.clear();
  persistedExpandedProjectCwdsDefined = false;
}

/**
 * Retains preferences only for the authoritative snapshot's workspace roots.
 * Callers pass normalized keys (`projectCwdKey`).
 */
export function resetStaleRememberedProjectState(incomingCwdKeys: ReadonlySet<string>): void {
  if (incomingCwdKeys.size === 0) {
    resetRememberedProjectState();
    return;
  }
  const rememberedCwdKeys = new Set([
    ...persistedProjectOrderByCwd.keys(),
    ...persistedExpandedProjectCwds,
    ...persistedProjectNamesByCwd.keys(),
    ...persistedProjectAppearanceByCwd.keys(),
  ]);
  // An all-collapsed legacy payload has no identities to compare. Preserve it
  // for the first non-empty snapshot; remembering that snapshot upgrades it to
  // modern per-project state. An authoritative empty snapshot expires it above.
  if (persistedExpandedProjectCwdsDefined && rememberedCwdKeys.size === 0) {
    return;
  }
  let hasIncoming = false;
  for (const cwdKey of rememberedCwdKeys) {
    if (incomingCwdKeys.has(cwdKey)) {
      hasIncoming = true;
    } else {
      forgetProjectState(cwdKey);
    }
  }
  if (!hasIncoming) {
    resetRememberedProjectState();
    return;
  }
  // Close gaps left by removals so unknown projects sort after retained ones.
  const orderedCwds = [...persistedProjectOrderByCwd].toSorted((a, b) => a[1] - b[1]);
  for (const [index, [cwdKey]] of orderedCwds.entries()) {
    persistedProjectOrderByCwd.set(cwdKey, index);
  }
}

export function rememberProjectState(
  projects: ReadonlyArray<Pick<Project, "cwd" | "expanded" | "localName" | "appearance">>,
): void {
  for (const [index, project] of projects.entries()) {
    const cwdKey = projectCwdKey(project.cwd);
    if (project.expanded) {
      persistedExpandedProjectCwds.add(cwdKey);
    } else {
      persistedExpandedProjectCwds.delete(cwdKey);
    }
    // Callers pass the full ordered project list, so the array position is the
    // current order. Re-index known projects too, or the remembered order would
    // drift after reorderProjects.
    persistedProjectOrderByCwd.set(cwdKey, index);
    const localName = project.localName?.trim() ?? "";
    if (localName.length > 0) {
      persistedProjectNamesByCwd.set(cwdKey, localName);
    } else {
      persistedProjectNamesByCwd.delete(cwdKey);
    }
    if (project.appearance) {
      persistedProjectAppearanceByCwd.set(cwdKey, project.appearance);
    } else {
      persistedProjectAppearanceByCwd.delete(cwdKey);
    }
  }
  if (persistedProjectOrderByCwd.size > 0) {
    persistedExpandedProjectCwdsDefined = false;
  }
}

export function forgetProjectState(cwd: string): void {
  const cwdKey = projectCwdKey(cwd);
  persistedExpandedProjectCwds.delete(cwdKey);
  persistedProjectOrderByCwd.delete(cwdKey);
  persistedProjectNamesByCwd.delete(cwdKey);
  persistedProjectAppearanceByCwd.delete(cwdKey);
}

export function readPersistedState(initialState: AppState): AppState {
  if (typeof window === "undefined") return initialState;
  try {
    const raw = window.localStorage.getItem(PERSISTED_STATE_KEY);
    if (!raw) {
      resetRememberedProjectState();
      return initialState;
    }
    // SAFETY: localStorage is only writable by same-origin scripts. We validate the
    // persisted shape below, discarding any malformed entries and falling back to defaults.
    const parsed = JSON.parse(raw) as {
      expandedProjectCwds?: string[];
      projectOrderCwds?: string[];
      projectNamesByCwd?: Record<string, string>;
      projectAppearanceByCwd?: Record<string, unknown>;
    };
    resetRememberedProjectState();
    persistedExpandedProjectCwdsDefined =
      Array.isArray(parsed.expandedProjectCwds) && parsed.projectOrderCwds === undefined;
    for (const cwd of Array.isArray(parsed.expandedProjectCwds) ? parsed.expandedProjectCwds : []) {
      if (typeof cwd === "string" && cwd.length > 0) {
        persistedExpandedProjectCwds.add(projectCwdKey(cwd));
      }
    }
    for (const cwd of Array.isArray(parsed.projectOrderCwds) ? parsed.projectOrderCwds : []) {
      const cwdKey = typeof cwd === "string" ? projectCwdKey(cwd) : "";
      if (cwdKey.length > 0 && !persistedProjectOrderByCwd.has(cwdKey)) {
        persistedProjectOrderByCwd.set(cwdKey, persistedProjectOrderByCwd.size);
      }
    }
    const projectNamesByCwd =
      typeof parsed.projectNamesByCwd === "object" &&
      parsed.projectNamesByCwd !== null &&
      !Array.isArray(parsed.projectNamesByCwd)
        ? parsed.projectNamesByCwd
        : {};
    for (const [cwd, name] of Object.entries(projectNamesByCwd)) {
      if (typeof cwd !== "string" || cwd.length === 0 || typeof name !== "string") continue;
      const trimmedName = name.trim();
      if (trimmedName.length === 0) continue;
      persistedProjectNamesByCwd.set(projectCwdKey(cwd), trimmedName);
    }
    const projectAppearanceByCwd =
      typeof parsed.projectAppearanceByCwd === "object" &&
      parsed.projectAppearanceByCwd !== null &&
      !Array.isArray(parsed.projectAppearanceByCwd)
        ? parsed.projectAppearanceByCwd
        : {};
    for (const [cwd, value] of Object.entries(projectAppearanceByCwd)) {
      const appearance = parseProjectAppearance(value);
      if (cwd.length === 0 || !appearance) continue;
      persistedProjectAppearanceByCwd.set(projectCwdKey(cwd), appearance);
    }
    return { ...initialState };
  } catch {
    resetRememberedProjectState();
    return initialState;
  }
}

export function persistState(state: AppState): void {
  if (typeof window === "undefined" || !state.threadsHydrated) return;
  try {
    const projectNamesByCwd: Record<string, string> = {};
    const projectAppearanceByCwd: Record<string, ProjectAppearance> = {};
    for (const project of state.projects) {
      const localName = project.localName?.trim();
      if (localName && localName.length > 0) {
        projectNamesByCwd[projectCwdKey(project.cwd)] = localName;
      }
      if (project.appearance) {
        projectAppearanceByCwd[projectCwdKey(project.cwd)] = project.appearance;
      }
    }
    window.localStorage.setItem(
      PERSISTED_STATE_KEY,
      JSON.stringify({
        expandedProjectCwds: state.projects
          .filter((project) => project.expanded)
          .map((project) => projectCwdKey(project.cwd)),
        projectOrderCwds: state.projects.map((project) => projectCwdKey(project.cwd)),
        projectNamesByCwd,
        projectAppearanceByCwd,
      }),
    );
  } catch (error) {
    // Quota/private-mode storage failures are not actionable in the UI; log at
    // debug level so they are observable in devtools without breaking chat UX.
    console.debug("Failed to persist renderer state", error);
  }
}
