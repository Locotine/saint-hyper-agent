// FILE: projectRunStore.ts
// Purpose: Client-side projection of each host's server-owned dev-server registry, keyed by
//          host-qualified project id.
// Layer: Web UI state
// Exports: useProjectRunStore, projectRunsOfHost, applyProjectRunEvent

import type { ProjectDevServer, ProjectDevServerEvent, ProjectId } from "@saint/contracts";
import {
  LOCAL_HOST_ID,
  hostIdOf,
  scopeProject,
  type HostId,
  type ScopedProjectId,
} from "@saint/shared/hostId";
import { create } from "zustand";

/**
 * A tracked dev server as projected from the server. This mirrors the
 * `ProjectDevServer` contract exactly — the client no longer owns thread or
 * terminal identifiers, because dev servers are first-class server processes.
 */
export type ProjectRunState = ProjectDevServer;

interface ProjectRunStoreState {
  runsByProjectId: Record<ScopedProjectId, ProjectRunState>;
  // Every action is about one host's registry: this computer's unless `hostId` says otherwise.
  /** Replace the host's entire registry from an authoritative server snapshot. */
  replaceAll: (servers: ReadonlyArray<ProjectDevServer>, hostId?: HostId) => void;
  /** Insert or update a single tracked dev server. */
  upsertRun: (server: ProjectDevServer, hostId?: HostId) => void;
  /** Drop a tracked dev server by project id. */
  removeRun: (projectId: ProjectId, hostId?: HostId) => void;
}

/** One host's runs by its own project ids. */
export function projectRunsOfHost(
  runsByProjectId: Readonly<Record<ScopedProjectId, ProjectRunState>>,
  hostId: HostId,
): Record<ProjectId, ProjectRunState> {
  const runs: Record<ProjectId, ProjectRunState> = {};
  for (const [key, run] of Object.entries(runsByProjectId)) {
    if (hostIdOf(key as ScopedProjectId) === hostId) runs[run.projectId] = run;
  }
  return runs;
}

export const useProjectRunStore = create<ProjectRunStoreState>((set) => ({
  runsByProjectId: {},
  replaceAll: (servers, hostId = LOCAL_HOST_ID) =>
    set((state) => {
      const next: Record<ScopedProjectId, ProjectRunState> = {};
      for (const [key, run] of Object.entries(state.runsByProjectId)) {
        const scopedId = key as ScopedProjectId;
        if (hostIdOf(scopedId) !== hostId) next[scopedId] = run;
      }
      for (const server of servers) next[scopeProject(hostId, server.projectId)] = server;
      return { runsByProjectId: next };
    }),
  upsertRun: (server, hostId = LOCAL_HOST_ID) =>
    set((state) => ({
      runsByProjectId: {
        ...state.runsByProjectId,
        [scopeProject(hostId, server.projectId)]: server,
      },
    })),
  removeRun: (projectId, hostId = LOCAL_HOST_ID) =>
    set((state) => {
      const scopedId = scopeProject(hostId, projectId);
      if (!state.runsByProjectId[scopedId]) {
        return state;
      }
      const nextRunsByProjectId = { ...state.runsByProjectId };
      delete nextRunsByProjectId[scopedId];
      return { runsByProjectId: nextRunsByProjectId };
    }),
}));

/** Applies one event of a host's dev-server stream. */
export function applyProjectRunEvent(event: ProjectDevServerEvent, hostId: HostId): void {
  const store = useProjectRunStore.getState();
  if (event.type === "snapshot") store.replaceAll(event.servers, hostId);
  else if (event.type === "upserted") store.upsertRun(event.server, hostId);
  else store.removeRun(event.projectId, hostId);
}
