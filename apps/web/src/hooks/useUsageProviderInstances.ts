// FILE: useUsageProviderInstances.ts
// Purpose: The accounts whose usage is shown for a host: this computer's come from its settings,
//          a connected host's from what that host reports.
// Layer: Web hook
// Exports: useUsageProviderInstances

import { DEFAULT_SERVER_SETTINGS_VIEW, PROVIDER_DISPLAY_NAMES } from "@saint/contracts";
import { LOCAL_HOST_ID, type HostId } from "@saint/shared/hostId";
import {
  deriveProviderInstances,
  type ResolvedProviderInstance,
} from "@saint/shared/providerInstances";
import { useQuery } from "@tanstack/react-query";
import { useMemo } from "react";

import { resolveProviderInstancesForHost } from "~/lib/providerAvailability";
import { serverConfigQueryOptions, serverSettingsQueryOptions } from "~/lib/serverReactQuery";

export function useUsageProviderInstances(hostId: HostId): ReadonlyArray<ResolvedProviderInstance> {
  const localSettings = useQuery(serverSettingsQueryOptions()).data;
  const remoteStatuses = useQuery({
    ...serverConfigQueryOptions(hostId),
    enabled: hostId !== LOCAL_HOST_ID,
  }).data?.providers;

  return useMemo(() => {
    const localInstances = deriveProviderInstances(localSettings ?? DEFAULT_SERVER_SETTINGS_VIEW);
    if (hostId === LOCAL_HOST_ID) return localInstances;
    return resolveProviderInstancesForHost({
      hostId,
      localProviderInstances: localInstances
        .filter((instance) => instance.isDefault)
        .map(({ instanceId, driver }) => ({
          instanceId,
          provider: driver,
          driver,
          // The name of this computer's account says nothing about the host's.
          label: PROVIDER_DISPLAY_NAMES[driver],
          enabled: true,
          isDefault: true,
          supported: true,
        })),
      providerStatuses: remoteStatuses ?? [],
    }).map(({ instanceId, driver, label, enabled, isDefault }) => ({
      instanceId,
      driver,
      displayName: label,
      enabled,
      isDefault,
      config: {},
      environment: {},
      // A host names every default account after its provider; only a chosen name counts as one.
      raw: {
        driver,
        ...(isDefault && label === PROVIDER_DISPLAY_NAMES[driver] ? {} : { displayName: label }),
      },
    }));
  }, [hostId, localSettings, remoteStatuses]);
}
