// FILE: remoteProjectOrderStore.ts
// Purpose: The manual order of each connected host's projects in this computer's sidebar.
// Layer: UI state store
// Exports: useRemoteProjectOrderStore, moveProjectInOrder

import type { ProjectId } from "@saint/contracts";
import type { HostId } from "@saint/shared/hostId";
import { create } from "zustand";
import { createJSONStorage, persist } from "zustand/middleware";

import { createMemoryStorage } from "./lib/storage";

interface RemoteProjectOrderStore {
  orderByHostId: Partial<Record<HostId, readonly ProjectId[]>>;
  setOrder: (hostId: HostId, projectIds: readonly ProjectId[]) => void;
  forgetHost: (hostId: HostId) => void;
}

/** Moves a project to where another one sits; the same list back when either is missing. */
export function moveProjectInOrder(
  order: readonly ProjectId[],
  draggedId: ProjectId,
  targetId: ProjectId,
): readonly ProjectId[] {
  const from = order.indexOf(draggedId);
  const to = order.indexOf(targetId);
  if (from < 0 || to < 0 || from === to) return order;
  const next = order.filter((id) => id !== draggedId);
  next.splice(to, 0, draggedId);
  return next;
}

export const useRemoteProjectOrderStore = create<RemoteProjectOrderStore>()(
  persist(
    (set) => ({
      orderByHostId: {},
      setOrder: (hostId, projectIds) =>
        set((state) => ({ orderByHostId: { ...state.orderByHostId, [hostId]: projectIds } })),
      forgetHost: (hostId) =>
        set((state) => {
          const { [hostId]: forgotten, ...orderByHostId } = state.orderByHostId;
          return forgotten ? { orderByHostId } : state;
        }),
    }),
    {
      name: "saint:remote-project-order:v1",
      storage: createJSONStorage(() =>
        typeof localStorage === "undefined" ? createMemoryStorage() : localStorage,
      ),
      merge: (persisted, current) => {
        const saved = (persisted as { orderByHostId?: unknown } | undefined)?.orderByHostId;
        const orderByHostId: Record<string, readonly ProjectId[]> = {};
        for (const [hostId, ids] of Object.entries(
          typeof saved === "object" && saved !== null ? saved : {},
        )) {
          if (Array.isArray(ids)) {
            orderByHostId[hostId] = ids.filter((id): id is ProjectId => typeof id === "string");
          }
        }
        return { ...current, orderByHostId };
      },
    },
  ),
);
