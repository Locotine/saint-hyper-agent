// FILE: useHostAutomations.ts
// Purpose: The automations attached to a connected host's threads, for the clock chip its rows
//          share with this computer's.
// Layer: Hook
// Exports: useHostAutomationsByThread, useHostAutomationEvents

import type { AutomationDefinition, AutomationListResult, ThreadId } from "@saint/contracts";
import { LOCAL_HOST_ID, type HostId } from "@saint/shared/hostId";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useSyncExternalStore } from "react";

import { apiFor } from "~/hosts/hostApi";
import { hostConnections } from "~/hosts/hostConnectionRegistry";
import { hostStores } from "~/hosts/hostStores";
import {
  applyAutomationEvent,
  automationQueryKey,
  groupAutomationsByContinuedThread,
} from "~/routes/-automations.shared";

/** A host pushes automation events only to its open automation page, so elsewhere this clock reads. */
const HOST_AUTOMATIONS_REFRESH_MS = 60_000;

// Module-level, so React Query reuses the grouping until the list changes.
const selectByThread = (result: AutomationListResult) =>
  groupAutomationsByContinuedThread(result.definitions);

/**
 * Every row and chat of a host shares one query. Undefined until read, when the host cannot say,
 * and for this computer, whose automations are pushed (see `useAutomations`).
 */
export function useHostAutomationsByThread(
  hostId: HostId,
): ReadonlyMap<ThreadId, readonly AutomationDefinition[]> | undefined {
  return useQuery({
    queryKey: [...automationQueryKey, hostId],
    queryFn: async () => {
      const api = apiFor(hostId);
      if (!api) throw new Error("This host is not connected.");
      return api.automation.list({});
    },
    enabled: hostId !== LOCAL_HOST_ID,
    select: selectByThread,
    staleTime: HOST_AUTOMATIONS_REFRESH_MS,
    refetchInterval: HOST_AUTOMATIONS_REFRESH_MS,
    refetchIntervalInBackground: false,
  }).data;
}

/**
 * Keeps a host's automation list current while its page is open, reading it again after a
 * reconnect. This computer's events are applied by the sidebar.
 */
export function useHostAutomationEvents(hostId: HostId): void {
  const queryClient = useQueryClient();
  const live = useSyncExternalStore(
    hostStores.subscribe,
    () => hostId !== LOCAL_HOST_ID && hostStores.status(hostId).status === "live",
  );
  // A reconnect can bring a new transport without the status leaving "live".
  const transport = useSyncExternalStore(hostConnections.subscribe, () =>
    hostConnections.peek(hostId),
  );
  useEffect(() => {
    if (!live) return;
    const queryKey = [...automationQueryKey, hostId];
    const unsubscribe = apiFor(hostId)?.automation.onEvent((event) => {
      queryClient.setQueryData<AutomationListResult>(queryKey, (prev) =>
        // One change is not the whole list; the first read brings that.
        prev || event.type === "snapshot" ? applyAutomationEvent(prev, event) : prev,
      );
    });
    void queryClient.invalidateQueries({ queryKey }, { cancelRefetch: false });
    return unsubscribe;
  }, [hostId, live, queryClient, transport]);
}
