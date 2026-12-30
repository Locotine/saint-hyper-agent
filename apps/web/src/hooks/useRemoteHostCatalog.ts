// FILE: useRemoteHostCatalog.ts
// Purpose: Read-only view of one remote host's projects and threads, from its host store.
// Layer: Hook
// Exports: useRemoteHostCatalog, useRemoteHostActivityThreads, RemoteHostCatalog

import { sshHostId, type HostId } from "@saint/shared/hostId";
import { useSyncExternalStore } from "react";

import { useAppSettings } from "../appSettings";
import { hostStores, type HostStreamStatus } from "../hosts/hostStores";
import {
  buildRemoteActivityThreadsFromState,
  buildRemoteCatalogFromState,
  type RemoteCatalogProject,
  type RemoteCatalogSortOptions,
  type RemoteCatalogThread,
} from "../lib/remoteHostCatalog";
import { useRemoteProjectOrderStore } from "../remoteProjectOrderStore";

export interface RemoteHostCatalog {
  readonly status: "loading" | "ready" | "error";
  readonly projects: readonly RemoteCatalogProject[];
  readonly message: string | null;
}

const LOADING: RemoteHostCatalog = { status: "loading", projects: [], message: null };
const EMPTY_ACTIVITY_THREADS: readonly RemoteCatalogThread[] = [];

const catalogCache = new Map<
  HostId,
  {
    projects: unknown;
    summaries: unknown;
    hydrated: boolean;
    stream: HostStreamStatus;
    options: RemoteCatalogSortOptions;
    result: RemoteHostCatalog;
  }
>();

const activityCache = new Map<
  HostId,
  {
    projects: unknown;
    summaries: unknown;
    result: readonly RemoteCatalogThread[];
  }
>();

/** The host's catalog from its store, stable until something it shows changes. */
function readHostCatalog(hostId: HostId, options: RemoteCatalogSortOptions): RemoteHostCatalog {
  const state = hostStores.peek(hostId)?.getState();
  const stream = hostStores.status(hostId);
  const projects = state?.projects;
  const summaries = state?.sidebarThreadSummaryById;
  const hydrated = state?.threadsHydrated ?? false;
  const cached = catalogCache.get(hostId);
  if (
    cached &&
    cached.projects === projects &&
    cached.summaries === summaries &&
    cached.hydrated === hydrated &&
    cached.stream === stream &&
    cached.options.sortOrder === options.sortOrder &&
    cached.options.attentionFirst === options.attentionFirst &&
    cached.options.projectSortOrder === options.projectSortOrder &&
    cached.options.manualProjectOrder === options.manualProjectOrder &&
    cached.options.hideAutomationRunThreads === options.hideAutomationRunThreads
  ) {
    return cached.result;
  }
  const entries = state ? buildRemoteCatalogFromState(state, options) : [];
  let result: RemoteHostCatalog;
  if (!hydrated) {
    result =
      stream.status === "stale" && stream.message
        ? { status: "error", projects: entries, message: stream.message }
        : LOADING;
  } else if (stream.status === "stale") {
    result = {
      status: "error",
      projects: entries,
      message: stream.message ?? "The host's server is not reachable.",
    };
  } else {
    result = { status: "ready", projects: entries, message: null };
  }
  catalogCache.set(hostId, {
    projects,
    summaries,
    hydrated,
    stream,
    options,
    result,
  });
  return result;
}

function readHostActivityThreads(hostId: HostId): readonly RemoteCatalogThread[] {
  const state = hostStores.peek(hostId)?.getState();
  const projects = state?.projects;
  const summaries = state?.sidebarThreadSummaryById;
  const cached = activityCache.get(hostId);
  if (cached && cached.projects === projects && cached.summaries === summaries) {
    return cached.result;
  }
  const result = state ? buildRemoteActivityThreadsFromState(state) : EMPTY_ACTIVITY_THREADS;
  activityCache.set(hostId, { projects, summaries, result });
  return result;
}

/** The sidebar's sort settings, as they apply to one host's lists. */
export function useRemoteCatalogSortOptions(hostId: HostId | null): RemoteCatalogSortOptions {
  const { settings } = useAppSettings();
  const manualProjectOrder = useRemoteProjectOrderStore((store) =>
    hostId === null ? undefined : store.orderByHostId[hostId],
  );
  return {
    sortOrder: settings.sidebarThreadSortOrder,
    attentionFirst: settings.sidebarThreadAttentionFirst,
    projectSortOrder: settings.sidebarProjectSortOrder,
    manualProjectOrder,
    hideAutomationRunThreads: !settings.showAutomationRunThreads,
  };
}

/** A host's projects and threads from its store, which `useRemoteHostStoreSync` keeps current. */
export function useRemoteHostCatalog(hostKey: string | null): RemoteHostCatalog {
  const hostId = hostKey === null ? null : sshHostId(hostKey);
  const options = useRemoteCatalogSortOptions(hostId);

  return useSyncExternalStore(hostStores.subscribe, () =>
    hostId === null ? LOADING : readHostCatalog(hostId, options),
  );
}

/** A host's running and attention-needing threads in stable creation order. */
export function useRemoteHostActivityThreads(
  hostKey: string | null,
): readonly RemoteCatalogThread[] {
  const hostId = hostKey === null ? null : sshHostId(hostKey);
  return useSyncExternalStore(hostStores.subscribe, () =>
    hostId === null ? EMPTY_ACTIVITY_THREADS : readHostActivityThreads(hostId),
  );
}
