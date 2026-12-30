import {
  type ProjectAgentOverview,
  type ProjectAgentStreamEvent,
  type ProjectAgentSummary,
  type ProjectId,
} from "@saint/contracts";
import { LOCAL_HOST_ID, type HostId } from "@saint/shared/hostId";
import { useEffect, useSyncExternalStore } from "react";
import { create, useStore as useZustandStore } from "zustand";

import { subscribeToWindowReturn } from "~/hooks/useRefreshOnWindowReturn";
import { apiFor, useHostId } from "~/hosts/hostScope";
import { hostStores } from "~/hosts/hostStores";
import { startVisibleInterval } from "~/lib/visibleInterval";
import { projectAgentOverviewConfigured } from "./projectAgentOverview.logic";

type ProjectAgentSummariesState = {
  summariesByProjectId: ReadonlyMap<ProjectId, ProjectAgentSummary>;
  loaded: boolean;
  // Only a completed list carries member lists. Stream rows land without them.
  membersLoaded: boolean;
  setSummaries: (
    summaries: readonly ProjectAgentSummary[],
    requestBaseline?: ReadonlyMap<ProjectId, ProjectAgentSummary>,
  ) => void;
  applySummary: (summary: ProjectAgentSummary) => void;
  applyOverview: (overview: ProjectAgentOverview) => void;
  applyEvent: (event: ProjectAgentStreamEvent) => void;
};

function summaryFromOverview(
  overview: ProjectAgentOverview,
  previous?: ProjectAgentSummary,
): ProjectAgentSummary {
  return {
    projectId: overview.projectId,
    configured: projectAgentOverviewConfigured(overview),
    coordinatorName: overview.config?.coordinatorName ?? null,
    coordinatorThreadId: overview.config?.coordinatorThreadId ?? null,
    coordinatorIcon: overview.config?.coordinatorIcon ?? null,
    coordinatorColor: overview.config?.coordinatorColor ?? null,
    coordinatorStatus: overview.coordinatorStatus,
    revision: overview.config?.revision ?? 0,
    pausedAt: overview.config?.pausedAt ?? null,
    archivedAt: overview.config?.archivedAt ?? null,
    // The overview has no member-index field; only listSummaries knows it.
    memberThreadIds: previous?.memberThreadIds,
    needsYouThreadIds: overview.workers
      ? overview.workers.filter((worker) => worker.needsYou).map((worker) => worker.threadId)
      : previous?.needsYouThreadIds,
    linkedProjectIds: overview.linkedProjectIds,
    // The goal text the dialog writes lives on the config; the authorized goal
    // row is a separate signal — either one counts as "has a goal".
    hasGoal: overview.goal !== null || (overview.config?.goal?.trim().length ?? 0) > 0,
    instructionsConfigured: previous?.instructionsConfigured,
  };
}

const createProjectAgentSummariesStore = (scheduleRefresh: () => void) =>
  create<ProjectAgentSummariesState>((set) => ({
    summariesByProjectId: new Map(),
    loaded: false,
    membersLoaded: false,
    setSummaries: (summaries, requestBaseline) =>
      set((current) => {
        const next = new Map(summaries.map((summary) => [summary.projectId, summary] as const));
        let membersLoaded = true;
        for (const [projectId, summary] of current.summariesByProjectId) {
          const incoming = next.get(projectId);
          const newerRevision = incoming !== undefined && summary.revision > incoming.revision;
          const baseline = requestBaseline?.get(projectId);
          const changedDuringRequest = requestBaseline !== undefined && baseline !== summary;
          const metadataChangedDuringRequest =
            changedDuringRequest &&
            (baseline === undefined ||
              (Object.keys({ ...baseline, ...summary }) as (keyof ProjectAgentSummary)[]).some(
                (key) => key !== "memberThreadIds" && baseline[key] !== summary[key],
              ));
          // A member-only patch must not replace fresh list status. Keep newer metadata,
          // including a row created while the request's older snapshot was loading.
          if (
            newerRevision ||
            (metadataChangedDuringRequest && (!incoming || incoming.revision <= summary.revision))
          ) {
            next.set(projectId, summary);
            // A Hub created during the request has no member list yet.
            if (!incoming) membersLoaded = false;
          }
          // Members merge apart from the revision, which index writes do not bump. The list
          // wins, plus ids a live index row added while it was loading.
          if (incoming) {
            const baselineMembers = new Set(requestBaseline?.get(projectId)?.memberThreadIds ?? []);
            const addedMembers = changedDuringRequest
              ? (summary.memberThreadIds ?? []).filter((id) => !baselineMembers.has(id))
              : [];
            next.set(projectId, {
              ...(next.get(projectId) ?? incoming),
              memberThreadIds: [...new Set([...(incoming.memberThreadIds ?? []), ...addedMembers])],
            });
          }
        }
        return { loaded: true, membersLoaded, summariesByProjectId: next };
      }),
    applySummary: (summary) =>
      set((current) => {
        const next = new Map(current.summariesByProjectId);
        next.set(summary.projectId, summary);
        return { summariesByProjectId: next, loaded: true };
      }),
    applyOverview: (overview) =>
      set((current) => {
        const next = new Map(current.summariesByProjectId);
        next.set(
          overview.projectId,
          summaryFromOverview(overview, current.summariesByProjectId.get(overview.projectId)),
        );
        return { summariesByProjectId: next, loaded: true };
      }),
    // Effects (the debounced re-list) stay out of the `set` updaters — a state
    // updater must be pure; scheduling inside one fires on every re-evaluation
    // and can loop the refresh it was meant to coalesce.
    applyEvent: (event) => {
      if (event.type === "snapshot") {
        set((current) => {
          const next = new Map(current.summariesByProjectId);
          next.set(
            event.overview.projectId,
            summaryFromOverview(
              event.overview,
              current.summariesByProjectId.get(event.overview.projectId),
            ),
          );
          return { summariesByProjectId: next };
        });
        return;
      }
      if (event.type === "config-upserted") {
        set((current) => {
          const previous = current.summariesByProjectId.get(event.config.projectId);
          const next = new Map(current.summariesByProjectId);
          next.set(event.config.projectId, {
            projectId: event.config.projectId,
            configured: projectAgentOverviewConfigured({ config: event.config }),
            coordinatorName: event.config.coordinatorName,
            coordinatorThreadId: event.config.coordinatorThreadId,
            coordinatorIcon: event.config.coordinatorIcon ?? null,
            coordinatorColor: event.config.coordinatorColor ?? null,
            coordinatorStatus:
              previous?.coordinatorStatus && previous.coordinatorStatus !== "unconfigured"
                ? previous.coordinatorStatus
                : "idle",
            revision: event.config.revision,
            pausedAt: event.config.pausedAt ?? null,
            archivedAt: event.config.archivedAt ?? null,
            memberThreadIds: previous?.memberThreadIds,
            needsYouThreadIds: previous?.needsYouThreadIds,
            linkedProjectIds: previous?.linkedProjectIds,
            hasGoal: (event.config.goal?.trim().length ?? 0) > 0 || previous?.hasGoal === true,
            instructionsConfigured: previous?.instructionsConfigured,
          });
          return { summariesByProjectId: next, loaded: true };
        });
        return;
      }
      if (event.type === "goal-upserted") {
        set((current) => {
          const previous = current.summariesByProjectId.get(event.goal.projectId);
          if (!previous?.configured) return current;
          const next = new Map(current.summariesByProjectId);
          next.set(event.goal.projectId, {
            ...previous,
            pausedAt: previous.pausedAt ?? null,
            archivedAt: previous.archivedAt ?? null,
            coordinatorStatus:
              event.goal.status === "paused"
                ? "paused"
                : event.goal.status === "active"
                  ? "running"
                  : event.goal.status === "stopped"
                    ? "stopped"
                    : previous.coordinatorStatus,
            hasGoal: event.goal.status === "active" || event.goal.status === "paused",
          });
          return { summariesByProjectId: next };
        });
        // A goal stop can't see config.goal here — the debounced re-list lands
        // the authoritative union of both goal signals.
        scheduleRefresh();
        return;
      }
      if (event.type === "document-head-updated") {
        // instructions.md content feeds the "Write instructions" chip state.
        if (event.head.logicalPath === "instructions.md") {
          scheduleRefresh();
        }
        return;
      }
      if (event.type === "thread-index-upserted") {
        set((current) => {
          const previous = current.summariesByProjectId.get(event.projectId);
          if (!previous) return current;
          // A live index row is a member now, before the re-list lands. An excluded
          // or archived row proves nothing: a task assignment can keep the thread,
          // so the re-list owns removals.
          const memberThreadIds = new Set(previous.memberThreadIds ?? []);
          const known = memberThreadIds.size;
          for (const row of event.threads) {
            if (!row.excluded && !row.archived) memberThreadIds.add(row.threadId);
          }
          if (memberThreadIds.size === known) return current;
          const next = new Map(current.summariesByProjectId);
          next.set(event.projectId, { ...previous, memberThreadIds: [...memberThreadIds] });
          return { summariesByProjectId: next };
        });
        scheduleRefresh();
        return;
      }
      if (event.type === "task-upserted" || event.type === "work-item-upserted") {
        // Task assignments change member threads; a coalesced re-list picks them
        // up. activity-appended no longer refreshes — group activity lands dozens
        // of rows per turn and none of them change the summary row.
        scheduleRefresh();
      }
    },
  }));

const SUMMARIES_POLL_INTERVAL_MS = 30_000;
const SUMMARIES_REFRESH_DEBOUNCE_MS = 400;

/** One computer's hub summaries: its store, and the loads that keep it current. */
function createProjectAgentSummariesSource(hostId: HostId) {
  const store = createProjectAgentSummariesStore(() => scheduleRefresh());
  let loadPromise: Promise<void> | null = null;
  let loadingFrom: ReturnType<typeof apiFor>;
  let refreshConsumers = 0;
  let stopRefresh: (() => void) | null = null;
  let refreshTimer: ReturnType<typeof setTimeout> | null = null;

  const load = async (): Promise<void> => {
    const api = apiFor(hostId);
    // A load over a connection that was since replaced answers nobody.
    if (loadPromise && loadingFrom === api) return loadPromise;
    loadingFrom = api;
    const current = (async () => {
      if (!api?.projectAgent?.listSummaries) {
        // A host that is not connected keeps the hubs it last reported.
        if (hostId === LOCAL_HOST_ID) store.getState().setSummaries([]);
        return;
      }
      try {
        const requestBaseline = store.getState().summariesByProjectId;
        const result = await api.projectAgent.listSummaries({});
        store.getState().setSummaries(result.summaries, requestBaseline);
      } catch {
        // Preserve membership and cards through a transient failure. The shared
        // visible poll (including an unfinished initial load) retries next period.
      }
    })().finally(() => {
      if (loadPromise === current) loadPromise = null;
    });
    loadPromise = current;
    return current;
  };

  // Closed Hubs have no project stream subscription. One shared visible poll keeps
  // their recovery badges current without subscribing every Hub in the workspace.
  const retainRefresh = (): (() => void) => {
    refreshConsumers += 1;
    if (refreshConsumers === 1) {
      const stopInterval = startVisibleInterval(() => {
        const { loaded, summariesByProjectId } = store.getState();
        if (!loaded || summariesByProjectId.size > 0) {
          void load();
        }
      }, SUMMARIES_POLL_INTERVAL_MS);
      const stopWindowReturn = subscribeToWindowReturn(load);
      stopRefresh = () => {
        stopInterval();
        stopWindowReturn();
      };
    }
    return () => {
      refreshConsumers -= 1;
      if (refreshConsumers === 0) {
        stopRefresh?.();
        stopRefresh = null;
      }
    };
  };

  // Summaries feed the sidebar's configured/status affordances even for projects
  // whose panel is closed, where no open project-agent subscription patches them
  // through. The always-on automation stream schedules one coalesced re-list.
  const scheduleRefresh = () => {
    if (refreshTimer !== null) return;
    refreshTimer = setTimeout(() => {
      refreshTimer = null;
      void load();
    }, SUMMARIES_REFRESH_DEBOUNCE_MS);
  };

  return { store, load, retainRefresh, scheduleRefresh };
}

const summariesSources = new Map<HostId, ReturnType<typeof createProjectAgentSummariesSource>>();

/** The hub summaries of this computer or of a connected host. */
export function projectAgentSummariesFor(hostId: HostId) {
  let source = summariesSources.get(hostId);
  if (!source) {
    source = createProjectAgentSummariesSource(hostId);
    summariesSources.set(hostId, source);
  }
  return source;
}

/** This computer's hub summaries. */
export const useProjectAgentSummariesStore = projectAgentSummariesFor(
  LOCAL_HOST_ID as HostId,
).store;
export const loadProjectAgentSummaries = projectAgentSummariesFor(LOCAL_HOST_ID as HostId).load;

export function coordinatorThreadIdSet(
  summaries: Iterable<ProjectAgentSummary>,
): ReadonlySet<string> {
  const ids = new Set<string>();
  for (const summary of summaries) {
    if (summary.configured && summary.coordinatorThreadId) {
      ids.add(summary.coordinatorThreadId);
    }
  }
  return ids;
}

// One Set per summaries-map reference: returning a fresh Set each render used to churn
// every downstream memo dep even when no coordinator id changed.
const coordinatorThreadIdSetCache = new WeakMap<
  ReadonlyMap<ProjectId, ProjectAgentSummary>,
  ReadonlySet<string>
>();

function cachedCoordinatorThreadIdSet(
  summariesByProjectId: ReadonlyMap<ProjectId, ProjectAgentSummary>,
): ReadonlySet<string> {
  const cached = coordinatorThreadIdSetCache.get(summariesByProjectId);
  if (cached) return cached;
  const next = coordinatorThreadIdSet(summariesByProjectId.values());
  coordinatorThreadIdSetCache.set(summariesByProjectId, next);
  return next;
}

/**
 * The hidden coordinator threads, read from the summaries the sidebar keeps loaded and
 * live. For surfaces beside the sidebar that only filter threads; they do not start
 * another load or event subscription.
 */
export function useCoordinatorThreadIds(): ReadonlySet<string> {
  return cachedCoordinatorThreadIdSet(
    useZustandStore(
      projectAgentSummariesFor(useHostId()).store,
      (state) => state.summariesByProjectId,
    ),
  );
}

/** The hub summaries of the computer the caller renders for, loaded and kept live. */
export function useProjectAgentSummaries() {
  const hostId = useHostId();
  const source = projectAgentSummariesFor(hostId);
  const summariesByProjectId = useZustandStore(source.store, (state) => state.summariesByProjectId);
  const loaded = useZustandStore(source.store, (state) => state.loaded);
  const membersLoaded = useZustandStore(source.store, (state) => state.membersLoaded);
  const applyOverview = useZustandStore(source.store, (state) => state.applyOverview);
  // A host's connection is replaced on reconnect: the new one is loaded and followed afresh.
  const hostApi = useSyncExternalStore(hostStores.subscribe, () =>
    hostId === LOCAL_HOST_ID ? null : (apiFor(hostId) ?? null),
  );

  useEffect(() => {
    const releaseRefresh = source.retainRefresh();
    void source.load();
    const api = hostApi ?? apiFor(hostId);
    if (!api?.projectAgent) return releaseRefresh;
    const { applyEvent } = source.store.getState();
    const unsubscribe = api.projectAgent.onEvent((event) => {
      applyEvent(event);
    });
    const unsubscribeAutomation =
      api.automation?.onEvent((event) => {
        if (
          event.type === "snapshot" ||
          event.type === "definition-upserted" ||
          event.type === "run-upserted"
        ) {
          source.scheduleRefresh();
        }
      }) ?? (() => {});
    return () => {
      releaseRefresh();
      unsubscribe();
      unsubscribeAutomation();
    };
  }, [hostApi, hostId, source]);

  return {
    summariesByProjectId,
    loaded,
    membersLoaded,
    applyOverview,
    refresh: source.load,
    summaryFor: (projectId: ProjectId | null | undefined) =>
      projectId ? (summariesByProjectId.get(projectId) ?? null) : null,
    coordinatorThreadIds: cachedCoordinatorThreadIdSet(summariesByProjectId),
  };
}
