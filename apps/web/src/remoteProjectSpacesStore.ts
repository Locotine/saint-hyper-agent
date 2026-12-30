// FILE: remoteProjectSpacesStore.ts
// Purpose: Which of this computer's Spaces a connected host's project is filed in. Spaces are this
//          computer's own grouping, so the host is not told.
// Layer: UI state store
// Exports: useRemoteProjectSpacesStore, isRemoteProjectInSpace, knownSpace, FiledSpace

import type { SpaceId } from "@saint/contracts";
import { unscopeProject, type HostId, type ScopedProjectId } from "@saint/shared/hostId";
import { create } from "zustand";
import { createJSONStorage, persist } from "zustand/middleware";

import { createMemoryStorage } from "./lib/storage";
import type { Space } from "./types";

/** `undefined`: not filed, so it lists in every Space. `null`: the default Space. */
export type FiledSpace = SpaceId | null | undefined;

interface RemoteProjectSpacesStore {
  spaceByProjectId: Partial<Record<ScopedProjectId, SpaceId | null>>;
  fileProject: (projectId: ScopedProjectId, spaceId: FiledSpace) => void;
  forgetHost: (hostId: HostId) => void;
}

/** The Space a project is filed in, or undefined when that Space was deleted since. */
export function knownSpace(filed: FiledSpace, spaces: readonly Pick<Space, "id">[]): FiledSpace {
  return filed == null || spaces.some((space) => space.id === filed) ? filed : undefined;
}

/** Whether a host's project lists in the active Space. */
export function isRemoteProjectInSpace(
  filed: FiledSpace,
  activeSpaceId: SpaceId | null,
  spaces: readonly Pick<Space, "id">[],
): boolean {
  const space = knownSpace(filed, spaces);
  return space === undefined || space === activeSpaceId;
}

function withoutProjects(
  current: RemoteProjectSpacesStore["spaceByProjectId"],
  drop: (projectId: ScopedProjectId) => boolean,
) {
  return Object.fromEntries(
    Object.entries(current).filter(([projectId]) => !drop(projectId as ScopedProjectId)),
  ) as RemoteProjectSpacesStore["spaceByProjectId"];
}

export const useRemoteProjectSpacesStore = create<RemoteProjectSpacesStore>()(
  persist(
    (set) => ({
      spaceByProjectId: {},
      fileProject: (projectId, spaceId) =>
        set((state) => ({
          spaceByProjectId:
            spaceId === undefined
              ? withoutProjects(state.spaceByProjectId, (id) => id === projectId)
              : { ...state.spaceByProjectId, [projectId]: spaceId },
        })),
      forgetHost: (hostId) =>
        set((state) => ({
          spaceByProjectId: withoutProjects(
            state.spaceByProjectId,
            (id) => unscopeProject(id).hostId === hostId,
          ),
        })),
    }),
    {
      name: "saint:remote-project-spaces:v1",
      storage: createJSONStorage(() =>
        typeof localStorage === "undefined" ? createMemoryStorage() : localStorage,
      ),
      merge: (persisted, current) => {
        const saved = (persisted as { spaceByProjectId?: unknown } | undefined)?.spaceByProjectId;
        const spaceByProjectId: Record<string, SpaceId | null> = {};
        for (const [projectId, spaceId] of Object.entries(
          typeof saved === "object" && saved !== null ? saved : {},
        )) {
          if (projectId.includes("~") && (spaceId === null || typeof spaceId === "string")) {
            spaceByProjectId[projectId] = spaceId as SpaceId | null;
          }
        }
        return { ...current, spaceByProjectId };
      },
    },
  ),
);
