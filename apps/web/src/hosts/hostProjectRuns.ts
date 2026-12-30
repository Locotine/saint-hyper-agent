// FILE: hostProjectRuns.ts
// Purpose: Mirrors a connected host's dev servers into the project-run store, as the root route
//          does for this computer's.
// Layer: Web host connections
// Exports: createHostProjectRunsSync

import type { NativeApi } from "@saint/contracts";
import type { HostId } from "@saint/shared/hostId";

import { applyProjectRunEvent, useProjectRunStore } from "../projectRunStore";

export type HostProjectRunsApi = {
  readonly projects: Pick<NativeApi["projects"], "listDevServers" | "onDevServerEvent">;
};

export function createHostProjectRunsSync(deps: {
  readonly api: (hostId: HostId) => HostProjectRunsApi | undefined;
  /** The host's dev servers changed, so what listens on its ports may have too. */
  readonly onChange: (hostId: HostId) => void;
}) {
  const following = new Map<HostId, { api: HostProjectRunsApi; unsubscribe: () => void }>();

  /** Drops the host's runs as well: nothing here can tell whether they still go on. */
  const stop = (hostId: HostId) => {
    const entry = following.get(hostId);
    if (!entry) return;
    following.delete(hostId);
    entry.unsubscribe();
    useProjectRunStore.getState().replaceAll([], hostId);
  };

  return {
    /** Safe to repeat for a host that is already followed on the same connection. */
    start(hostId: HostId) {
      const api = deps.api(hostId);
      if (following.get(hostId)?.api === api) return;
      stop(hostId);
      if (!api) return;
      const entry = {
        api,
        unsubscribe: api.projects.onDevServerEvent((event) => {
          applyProjectRunEvent(event, hostId);
          deps.onChange(hostId);
        }),
      };
      following.set(hostId, entry);
      // The stream may have sent its snapshot before this listener was added.
      void api.projects
        .listDevServers()
        .then(({ servers }) => {
          if (following.get(hostId) !== entry) return;
          useProjectRunStore.getState().replaceAll(servers, hostId);
          deps.onChange(hostId);
        })
        .catch(() => undefined);
    },
    stop,
    dispose() {
      for (const hostId of [...following.keys()]) stop(hostId);
    },
  };
}
