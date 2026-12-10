// FILE: useRemoteHostCatalog.ts
// Purpose: Read-only view of one remote host's projects and threads, from its host store.
// Layer: Hook
// Exports: useRemoteHostCatalog, useRemoteHostActivityThreads, RemoteHostCatalog

import { sshHostId, type HostId } from "@saint/shared/hostId";
import { useSyncExternalStore } from "react";

import { useAppSettings, type SidebarThreadSortOrder } from "../appSettings";
import { hostStores, type HostStreamStatus } from "../hosts/hostStores";
import {
  buildRemoteActivityThreadsFromState,
  buildRemoteCatalogFromState,
  type RemoteCatalogProject,
  type RemoteCatalogThread,
} from "../lib/remoteHostCatalog";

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
    sortOrder: SidebarThreadSortOrder;
    attentionFirst: boolean;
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
function readHostCatalog(
  hostId: HostId,
  sortOrder: SidebarThreadSortOrder,
  attentionFirst: boolean,
): RemoteHostCatalog {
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
    cached.sortOrder === sortOrder &&
    cached.attentionFirst === attentionFirst
  ) {
    return cached.result;
  }
  const entries = state ? buildRemoteCatalogFromState(state, { sortOrder, attentionFirst }) : [];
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
    sortOrder,
    attentionFirst,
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

/** A host's projects and threads from its store, which `useRemoteHostStoreSync` keeps current. */
export function useRemoteHostCatalog(hostKey: string | null): RemoteHostCatalog {
  const { settings } = useAppSettings();
  const sortOrder = settings.sidebarThreadSortOrder;
  const attentionFirst = settings.sidebarThreadAttentionFirst;
  const hostId = hostKey === null ? null : sshHostId(hostKey);
  return useSyncExternalStore(hostStores.subscribe, () =>
    hostId === null ? LOADING : readHostCatalog(hostId, sortOrder, attentionFirst),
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
