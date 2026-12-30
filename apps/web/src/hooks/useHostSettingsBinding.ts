// FILE: useHostSettingsBinding.ts
// Purpose: Reads and changes the settings a connected host's own server keeps, in the shape the
//          Settings panels already use. Nothing of this computer's settings is copied to the host.
// Layer: Web hook
// Exports: useHostSettingsBinding

import type { ServerSettingsView } from "@saint/contracts";
import type { HostId } from "@saint/shared/hostId";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useRef, useState } from "react";

import {
  type AppSettings,
  type AppSettingsBinding,
  appSettingsPatchToServerSettingsPatch,
  hostAppSettings,
  hostAppSettingsDefaults,
} from "../appSettings";
import { toastManager } from "../components/ui/toast";
import { projectApiFor } from "../lib/projectReactQuery";
import { providerDiscoveryQueryKeys } from "../lib/providerDiscoveryReactQuery";
import {
  invalidateProviderUsageQueries,
  reconcileRemoteHostProviderStatuses,
  serverSettingsQueryOptions,
} from "../lib/serverReactQuery";

export type HostSettingsBinding = AppSettingsBinding & {
  readonly updateSettingsAndWait: (patch: Partial<AppSettings>) => Promise<void>;
};

/** Which accounts exist and which are on: what the host has to probe again after a change. */
function accountSet(settings: ServerSettingsView): string {
  return JSON.stringify(
    Object.entries(settings.providerInstances).map(([id, instance]) => [id, instance.enabled]),
  );
}

export function useHostSettingsBinding(hostId: HostId): {
  readonly binding: HostSettingsBinding | null;
  readonly error: Error | null;
} {
  const queryClient = useQueryClient();
  const options = serverSettingsQueryOptions(hostId);
  const query = useQuery(options);
  // Shown until the host answers, so that a second edit builds on the first.
  const [pending, setPending] = useState<Partial<AppSettings>>({});
  const queue = useRef<Promise<void>>(Promise.resolve());
  const queued = useRef(0);

  const save = async (patch: Partial<AppSettings>) => {
    const api = projectApiFor(hostId);
    const before = queryClient.getQueryData(options.queryKey) ?? (await api.server.getSettings());
    const serverPatch = appSettingsPatchToServerSettingsPatch(patch, before);
    if (Object.keys(serverPatch).length === 0) return;
    const after = await api.server.updateSettings(serverPatch);
    queryClient.setQueryData(options.queryKey, after);
    await queryClient.invalidateQueries({ queryKey: providerDiscoveryQueryKeys.all });
    if (patch.disabledProviders === undefined && accountSet(before) === accountSet(after)) return;
    const { providers } = await api.server.refreshProviders();
    await reconcileRemoteHostProviderStatuses(queryClient, hostId, providers);
    await invalidateProviderUsageQueries(queryClient);
  };

  const updateSettingsAndWait = (patch: Partial<AppSettings>): Promise<void> => {
    queued.current += 1;
    setPending((current) => ({ ...current, ...patch }));
    const saved = queue.current
      .then(() => save(patch))
      .catch(async (error: unknown) => {
        toastManager.add({
          type: "error",
          title: "Could not save this on the host",
          description: error instanceof Error ? error.message : "Try again.",
        });
        await queryClient.invalidateQueries({ queryKey: options.queryKey });
      })
      .finally(() => {
        queued.current -= 1;
        if (queued.current === 0) setPending({});
      });
    queue.current = saved;
    return saved;
  };

  return {
    binding: query.data
      ? {
          settings: { ...hostAppSettings(query.data), ...pending },
          defaults: hostAppSettingsDefaults(),
          updateSettings: (patch) => void updateSettingsAndWait(patch),
          updateSettingsAndWait,
        }
      : null,
    error: query.error,
  };
}
