// FILE: useRemoteHostStoreSync.ts
// Purpose: Mounts the per-host store sync: one shell pump per connected remote host, driven by
//          the desktop's host states.
// Layer: Hook
// Exports: useRemoteHostStoreSync

import { WS_CHANNELS, WS_METHODS, type DesktopRemoteSshState } from "@saint/contracts";
import { sshHostId, type HostId } from "@saint/shared/hostId";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useRef, useSyncExternalStore } from "react";

import { apiFor } from "../hosts/hostApi";
import {
  hostBehaviorSettings,
  pushHostBehaviorSettings,
  type HostBehaviorSettings,
} from "../hosts/hostBehaviorSettings";
import { serveHostBrowser } from "../hosts/hostBrowserRelay";
import { hostConnections } from "../hosts/hostConnectionRegistry";
import { createHostProjectRunsSync } from "../hosts/hostProjectRuns";
import { createHostShellPump } from "../hosts/hostShellPump";
import { forgetHostClientState } from "../hosts/forgetHostClientState";
import { createHostStoreSync } from "../hosts/hostStoreSync";
import {
  INITIAL_AUTO_RECONNECT_ENTRY,
  reconnectRemoteHost,
  stepAutoReconnect,
  type AutoReconnectEntry,
} from "../hosts/hostReconnect";
import { hostStores } from "../hosts/hostStores";
import { remoteSshBridge } from "../lib/devLoopbackHosts";
import { forwardRemoteHostUrl } from "../lib/remoteServerForward";
import { recordTerminalActivity } from "../lib/recordTerminalActivity";
import { withHostKey } from "../lib/projectReactQuery";
import {
  isLanRelayRemoteSshAvailable,
  subscribeLanRelayRemoteSshAvailability,
} from "../lib/lanRelayRemoteSshBridge";
import {
  clearRemoteHostProviderStatusState,
  markRemoteHostProviderStatusesStale,
  reconcileRemoteHostProviderStatuses,
  refreshRemoteHostProviderStatuses,
  serverQueryKeys,
  serverSettingsQueryOptions,
} from "../lib/serverReactQuery";

const AUTO_RECONNECT_TICK_MS = 5_000;

function tellHost(hostId: HostId, wanted: HostBehaviorSettings | null): void {
  const api = wanted ? apiFor(hostId) : undefined;
  if (!api || !wanted) return;
  // The next connection tries again.
  void pushHostBehaviorSettings(api, wanted).catch((error: unknown) => {
    console.warn("Could not send settings to the host", error);
  });
}

export function useRemoteHostStoreSync(state: DesktopRemoteSshState): void {
  const queryClient = useQueryClient();
  const syncRef = useRef<ReturnType<typeof createHostStoreSync> | null>(null);
  const stateRef = useRef(state);
  stateRef.current = state;
  const settingsQuery = useQuery(serverSettingsQueryOptions());
  const behavior = settingsQuery.data ? hostBehaviorSettings(settingsQuery.data) : null;
  const behaviorRef = useRef(behavior);
  behaviorRef.current = behavior;
  const behaviorKey = behavior ? JSON.stringify(behavior) : null;
  useEffect(() => {
    if (!behaviorKey) return;
    for (const { hostKey } of stateRef.current.hosts) {
      if (!hostKey) continue;
      const hostId = sshHostId(hostKey);
      if (hostStores.status(hostId).status === "live") tellHost(hostId, behaviorRef.current);
    }
  }, [behaviorKey]);
  const lanRelayAvailable = useSyncExternalStore(
    subscribeLanRelayRemoteSshAvailability,
    isLanRelayRemoteSshAvailable,
    () => false,
  );

  // Brings back a host whose tunnel the desktop gave up on, or whose stream went quiet behind a
  // tunnel that still looks connected, so a dropped host heals without a click.
  useEffect(() => {
    const entries = new Map<string, AutoReconnectEntry>();
    const inFlight = new Set<string>();
    const timer = setInterval(() => {
      const current = stateRef.current;
      const now = Date.now();
      for (const hostState of current.hosts) {
        const hostKey = hostState.hostKey;
        if (!hostKey || inFlight.has(hostKey)) continue;
        const hostId = sshHostId(hostKey);
        const transportIncompatible = hostConnections.peek(hostId)?.getState() === "incompatible";
        const step = stepAutoReconnect(entries.get(hostKey) ?? INITIAL_AUTO_RECONNECT_ENTRY, {
          now,
          phase: hostState.phase,
          streamStatus: hostStores.status(hostId).status,
          autoReconnectSuppressed:
            hostState.autoReconnectSuppressed === true || transportIncompatible,
        });
        entries.set(hostKey, step.entry);
        if (!step.reconnect) continue;
        inFlight.add(hostKey);
        void reconnectRemoteHost({
          host: hostState.host,
          hostKey,
          remoteRoot:
            current.savedHosts.find((saved) => saved.hostKey === hostKey)?.remoteRoot ?? null,
          hostState,
        })
          .catch(() => undefined)
          .finally(() => inFlight.delete(hostKey));
      }
    }, AUTO_RECONNECT_TICK_MS);
    return () => clearInterval(timer);
  }, []);

  useEffect(() => {
    const bridge = remoteSshBridge();
    if (!bridge) return;
    const hostEventUnsubs = new Map<HostId, () => void>();
    const refreshGenerations = new Map<HostId, number>();
    const bumpRefreshGeneration = (hostId: HostId): number => {
      const next = (refreshGenerations.get(hostId) ?? 0) + 1;
      refreshGenerations.set(hostId, next);
      return next;
    };
    const detachHostEvents = (hostId: HostId) => {
      const unsub = hostEventUnsubs.get(hostId);
      if (unsub) {
        hostEventUnsubs.delete(hostId);
        unsub();
      }
    };
    const projectRuns = createHostProjectRunsSync({
      api: apiFor,
      onChange: (hostId) =>
        void queryClient.invalidateQueries({
          queryKey: withHostKey(serverQueryKeys.localServers(), hostId),
        }),
    });
    const sync = createHostStoreSync({
      wsUrl: bridge.wsUrl,
      acquire: hostConnections.acquire,
      startPump: createHostShellPump,
      store: hostStores.get,
      setStatus: (hostId, status, message) => {
        hostStores.setStatus(hostId, status, message);
        if (status === "live") {
          tellHost(hostId, behaviorRef.current);
          projectRuns.start(hostId);
          // Subscribe to remote provider health updates and kick off a live
          // provider refresh immediately once the socket is live: remote SSH
          // servers start with an empty status cache, so without an explicit
          // refresh their enabled providers (codex/claudeAgent) stay unprobed.
          const generation = bumpRefreshGeneration(hostId);
          detachHostEvents(hostId);
          const transport = hostConnections.peek(hostId);
          if (transport) {
            const latest = transport.getLatestPush(WS_CHANNELS.serverProviderStatusesUpdated)?.data;
            if (latest) {
              void reconcileRemoteHostProviderStatuses(queryClient, hostId, latest.providers).catch(
                () => undefined,
              );
            }
            const stopTerminals = apiFor(hostId)?.terminal.onEvent((event) =>
              recordTerminalActivity(hostId, event),
            );
            const stopProviders = transport.subscribe(
              WS_CHANNELS.serverProviderStatusesUpdated,
              (message) => {
                if (refreshGenerations.get(hostId) !== generation) return;
                void reconcileRemoteHostProviderStatuses(
                  queryClient,
                  hostId,
                  message.data.providers,
                ).catch(() => undefined);
              },
            );
            const stopBrowser = serveHostBrowser({
              browser: window.desktopBridge?.browser,
              subscribe: (listener) =>
                transport.subscribe(WS_CHANNELS.browserRelayEvent, (message) =>
                  listener(message.data),
                ),
              answer: (input) => transport.request(WS_METHODS.browserRelayAnswer, input),
              isForeignThread: (threadId) =>
                hostStores
                  .hostIds()
                  .some(
                    (other) =>
                      other !== hostId &&
                      hostStores.get(other).getState().sidebarThreadSummaryById[threadId] !==
                        undefined,
                  ),
              forwardUrl: (url) =>
                forwardRemoteHostUrl(
                  url,
                  stateRef.current.hosts.find(
                    ({ hostKey }) => hostKey && sshHostId(hostKey) === hostId,
                  )?.host ?? null,
                ),
            });
            hostEventUnsubs.set(hostId, () => {
              stopBrowser();
              stopProviders();
              stopTerminals?.();
            });
          }
          void refreshRemoteHostProviderStatuses(queryClient, hostId, {
            isCurrent: () => refreshGenerations.get(hostId) === generation,
          }).catch(() => undefined);
        } else {
          projectRuns.stop(hostId);
          bumpRefreshGeneration(hostId);
          detachHostEvents(hostId);
          markRemoteHostProviderStatusesStale(queryClient, hostId);
        }
      },
      removeStore: (hostId) => {
        projectRuns.stop(hostId);
        bumpRefreshGeneration(hostId);
        detachHostEvents(hostId);
        clearRemoteHostProviderStatusState(queryClient, hostId);
        hostStores.remove(hostId);
        forgetHostClientState(hostId);
      },
    });
    syncRef.current = sync;
    const savedKeys = new Set(
      stateRef.current.savedHosts.flatMap((saved) => (saved.hostKey ? [saved.hostKey] : [])),
    );
    sync.reconcile(stateRef.current.hosts, savedKeys);
    return () => {
      for (const hostId of refreshGenerations.keys()) {
        bumpRefreshGeneration(hostId);
      }
      for (const unsub of hostEventUnsubs.values()) unsub();
      hostEventUnsubs.clear();
      projectRuns.dispose();
      sync.dispose();
      syncRef.current = null;
    };
  }, [lanRelayAvailable, queryClient]);

  useEffect(() => {
    const savedKeys = new Set(
      state.savedHosts.flatMap((saved) => (saved.hostKey ? [saved.hostKey] : [])),
    );
    syncRef.current?.reconcile(state.hosts, savedKeys);
  }, [state]);
}
