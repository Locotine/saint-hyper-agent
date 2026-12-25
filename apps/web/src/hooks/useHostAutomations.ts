// FILE: useHostAutomations.ts
// Purpose: The automations attached to a connected host's threads, for the clock chip its rows
//          share with this computer's.
// Layer: Hook
// Exports: useHostAutomationsByThread

import type { AutomationDefinition, AutomationListResult, ThreadId } from "@saint/contracts";
import { LOCAL_HOST_ID, type HostId } from "@saint/shared/hostId";
import { useQuery } from "@tanstack/react-query";

import { apiFor } from "~/hosts/hostApi";
import {
  automationQueryKey,
  groupAutomationsByContinuedThread,
} from "~/routes/-automations.shared";

/** A host pushes no automation events to this window, so its list is read again on this clock. */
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
