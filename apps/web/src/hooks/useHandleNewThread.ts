import {
  LOCAL_HOST_ID,
  scopeLocalThread,
  scopeLocalProject,
  scopeThread,
} from "@saint/shared/hostId";
import { type ProjectId, type ProviderInstanceId, ThreadId } from "@saint/contracts";
import { getDefaultModel } from "@saint/shared/model";
import { useNavigate, useRouter } from "@tanstack/react-router";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { startTransition, useMemo } from "react";
import {
  getProviderInstanceOptions,
  resolveSelectableProviderInstanceId,
  useAppSettings,
} from "../appSettings";
import { toastManager } from "../components/ui/toast";
import { requestComposerFocus } from "../composerFocusRequestStore";
import { createHostThread, defaultHostEnvMode } from "../hosts/hostThreadCreate";
import { useHostId } from "../hosts/hostScope";
import { prefetchModelsForNewThread } from "../lib/providerModelPrefetch";
import { hasActiveComposerSend } from "../lib/composerSendOwnership";
import { useProviderStatusesForLocalConfig } from "../hooks/useProviderStatusesForLocalConfig";
import {
  hasReconciledServerProviderStatuses,
  serverConfigQueryOptions,
} from "../lib/serverReactQuery";
import {
  type ComposerThreadDraftState,
  type DraftThreadState,
  resolveDefaultModelSelection,
  resolvePreferredComposerModelSelection,
  useComposerDraftStore,
} from "../composerDraftStore";
import { localProjectDraftThread } from "../composerDraftDomain";
import {
  applyGroupWorkerRoutingDefaults,
  resolveGroupContainerThreadDefaults,
} from "../lib/groupWorkerRouting";
import {
  findProviderStatus,
  isProviderUsable,
  resolveAvailableProviderPreference,
} from "../lib/providerAvailability";
import {
  buildDraftThreadContextPatch,
  createActiveDraftThreadSnapshot,
  createActiveThreadSnapshot,
  createFreshDraftThreadSeed,
  resolveTerminalThreadCreationState,
  resolveThreadBootstrapPlan,
  type NewThreadOptions,
} from "../lib/threadBootstrap";
import { promoteThreadCreate } from "../lib/threadCreatePromotion";
import {
  draftNavigationSlotKey,
  runDraftNavigationOnce,
  stageDraftNavigation,
} from "../lib/stagedDraftNavigation";
import { newCommandId, newThreadId } from "../lib/utils";
import { readLocalNativeApi } from "../nativeApi";
import { useFocusedChatContext } from "../focusedChatContext";
import { useStore } from "../store";
import { useProjectEnvironmentStore } from "../projectEnvironmentStore";
import { useTemporaryThreadStore } from "../temporaryThreadStore";
import { useTerminalStateStore } from "../terminalStateStore";

export interface NewThreadNavigationOptions {
  /**
   * Search params applied when the hook navigates to the created thread.
   * Lets callers keep view-level state (e.g. the editor workspace view)
   * across the route change; default navigation clears all search params.
   */
  search?: (previous: Record<string, unknown>) => Record<string, unknown>;
}

// Coordinator hand-off threads never mint through this hook, so every caller
// here is a user-initiated surface: a fresh chat draft minted inside a group
// container seeds from the group's workerRouting via the same helper the
// Groups new-chat path uses. Stored/route reuse paths keep the user's
// existing selections.
export function useHandleNewThread() {
  const hostId = useHostId();
  const projects = useStore((store) => store.projects);
  const { settings, serverSettings } = useAppSettings();
  const providerInstances = useMemo(() => getProviderInstanceOptions(settings), [settings]);
  const resolveProviderForInstanceId = (instanceId: ProviderInstanceId) =>
    providerInstances.find((instance) => instance.instanceId === instanceId)?.provider ?? null;
  const queryClient = useQueryClient();
  const serverConfigQuery = useQuery(serverConfigQueryOptions());
  const serverCwd = serverConfigQuery.data?.cwd ?? null;
  const providerStatuses = useProviderStatusesForLocalConfig();
  const providerStatusesReconciled = hasReconciledServerProviderStatuses(queryClient);
  const navigate = useNavigate();
  const router = useRouter();
  const { activeDraftThread, activeProjectId, activeThread, focusedThreadId, routeThreadId } =
    useFocusedChatContext();
  const openChatThreadPage = useTerminalStateStore((store) => store.openChatThreadPage);
  const openTerminalThreadPage = useTerminalStateStore((store) => store.openTerminalThreadPage);
  const clearTerminalState = useTerminalStateStore((store) => store.clearTerminalState);
  const markTemporaryThread = useTemporaryThreadStore((store) => store.markTemporaryThread);
  const clearTemporaryThread = useTemporaryThreadStore((store) => store.clearTemporaryThread);

  const handleNewThread = (
    projectId: ProjectId,
    options?: NewThreadOptions,
    navigation?: NewThreadNavigationOptions,
  ): Promise<ThreadId | null> => {
    // A chat on another host starts its new thread on that host, as the sidebar does:
    // composer drafts, sticky model and project env state all belong to this computer.
    if (hostId !== LOCAL_HOST_ID) {
      return (async () => {
        try {
          const threadId = await createHostThread(
            hostId,
            projectId,
            // A checkout prepared on the host (a pull request's branch or worktree) is kept;
            // worktree mode without one creates it on the host with the first message.
            {
              envMode: options?.worktreePath
                ? "worktree"
                : (options?.envMode ?? defaultHostEnvMode(hostId, projectId, options?.entryPoint)),
              worktreePath: options?.worktreePath,
              branch: options?.branch,
              entryPoint: options?.entryPoint,
            },
          );
          const scoped = scopeThread(hostId, threadId);
          if (options?.entryPoint === "terminal") {
            openTerminalThreadPage(scoped, { terminalOnly: true });
          } else {
            openChatThreadPage(scoped);
          }
          await navigate({
            to: "/$threadId",
            params: { threadId: scoped },
            ...(navigation?.search ? { search: navigation.search } : {}),
          });
          return threadId;
        } catch (error) {
          toastManager.add({
            type: "error",
            title: "Could not start a new thread on this host",
            description: error instanceof Error ? error.message : String(error),
          });
          return null;
        }
      })();
    }
    // Project/thread targets are not authoritative until hydration completes. Read the
    // store at call time so a stale UI callback cannot mint a draft during hydration.
    if (!useStore.getState().threadsHydrated) {
      return Promise.resolve(null);
    }

    const entryPoint = options?.entryPoint ?? "chat";
    const defaultEnvMode =
      (entryPoint === "chat"
        ? useProjectEnvironmentStore.getState().envModeByProjectId[scopeLocalProject(projectId)]
        : undefined) ?? settings.defaultThreadEnvMode;
    if (entryPoint === "chat") {
      const draftStore = useComposerDraftStore.getState();
      const draftThread = draftStore.getDraftThreadByProjectId(projectId, "chat");
      const draftComposer = draftThread
        ? (draftStore.draftsByThreadId[draftThread.threadId] ?? null)
        : null;
      const project = useStore.getState().projects.find((candidate) => candidate.id === projectId);

      prefetchModelsForNewThread(queryClient, {
        settings,
        serverSettings: serverSettings ?? null,
        hiddenProviders: settings.hiddenProviders,
        providerOverride: options?.provider ?? null,
        draftActiveProvider: draftComposer?.activeProvider ?? null,
        stickyActiveProvider: draftStore.stickyActiveProvider,
        projectDefaultProvider: project?.defaultModelSelection?.provider ?? null,
        projectCwd: project?.cwd ?? null,
        draftWorktreePath: draftThread?.worktreePath ?? null,
        worktreePath: options?.worktreePath ?? null,
        hasExplicitWorktreePath: options?.worktreePath !== undefined,
        fresh: options?.fresh === true,
        envMode: options?.envMode ?? draftThread?.envMode ?? defaultEnvMode,
        serverCwd,
        providerStatuses,
        statusesReconciled: providerStatusesReconciled,
        providerOrder: settings.providerOrder,
      });
    }
    const wantsTemporaryThread = options?.temporary === true;
    const applyProviderOverride = (threadId: ThreadId) => {
      if (!options?.provider) {
        return;
      }
      const defaultModel = getDefaultModel(options.provider);
      if (!defaultModel) {
        return;
      }
      setModelSelection(scopeLocalThread(threadId), {
        provider: options.provider,
        instanceId: resolveSelectableProviderInstanceId(settings, options.provider),
        model: defaultModel,
      });
    };
    // Puts back a composer draft that a draft-mapping change or the route swap removed. A
    // draft still present is newer than the snapshot (typed, sent, or re-selected while the
    // navigation settled) and must win, or the composer is rewritten mid-typing.
    const restoreComposerDraft = (
      threadId: ThreadId,
      draftState: ComposerThreadDraftState | null,
    ) => {
      if (!draftState) {
        return;
      }
      useComposerDraftStore.setState((state) => {
        if (state.draftsByThreadId[scopeLocalThread(threadId)] !== undefined) {
          return state;
        }
        return {
          draftsByThreadId: {
            ...state.draftsByThreadId,
            [threadId]: draftState,
          },
        };
      });
    };
    const activateThreadEntryPoint = (threadId: ThreadId) => {
      if (entryPoint === "terminal") {
        openTerminalThreadPage(scopeLocalThread(threadId), { terminalOnly: true });
        return;
      }
      openChatThreadPage(scopeLocalThread(threadId));
    };
    const {
      getDraftThread,
      getDraftThreadByProjectId,
      applyStickyState,
      clearDraftThread,
      registerDraftThread,
      setDraftThreadContext,
      setProjectDraftThreadId,
      setModelSelection,
    } = useComposerDraftStore.getState();
    const shouldForceFreshThread = options?.fresh === true;

    const storedDraftThreadCandidate = localProjectDraftThread(
      getDraftThreadByProjectId(projectId, entryPoint),
    );
    const latestActiveDraftThreadCandidate: DraftThreadState | null = focusedThreadId
      ? getDraftThread(scopeLocalThread(focusedThreadId))
      : null;
    const storedDraftThread =
      !shouldForceFreshThread &&
      !wantsTemporaryThread &&
      !(storedDraftThreadCandidate && hasActiveComposerSend(storedDraftThreadCandidate.threadId)) &&
      storedDraftThreadCandidate?.isTemporary !== true
        ? storedDraftThreadCandidate
        : null;
    const latestActiveDraftThread: DraftThreadState | null =
      !shouldForceFreshThread &&
      !wantsTemporaryThread &&
      !(focusedThreadId && hasActiveComposerSend(focusedThreadId)) &&
      latestActiveDraftThreadCandidate?.isTemporary !== true
        ? latestActiveDraftThreadCandidate
        : null;
    const bootstrapPlan = resolveThreadBootstrapPlan({
      storedDraftThread,
      latestActiveDraftThread,
      entryPoint,
      projectId,
      routeThreadId: focusedThreadId,
    });
    // Read from the store at call time so post-sync sidebar flows can use the latest project defaults.
    const projectDefaultModelSelection =
      useStore.getState().projects.find((project) => project.id === projectId)
        ?.defaultModelSelection ?? null;
    // The model pinned in Settings wins over the last-used one, unless this chat names its own provider.
    const pinnedModelSelection = options?.provider
      ? null
      : resolveDefaultModelSelection({
          defaultProvider: settings.defaultProvider,
          defaultModel: settings.defaultModel,
          defaultEffort: settings.defaultEffort,
        });
    const applyUsableStickyState = (threadId: ThreadId) => {
      applyStickyState(scopeLocalThread(threadId), pinnedModelSelection);
      if (options?.provider || !hasReconciledServerProviderStatuses(queryClient)) {
        return;
      }

      const draft =
        useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(threadId)] ?? null;
      const stickyProviderInstanceId = draft?.activeProvider ?? null;
      const stickyProvider = stickyProviderInstanceId
        ? resolveProviderForInstanceId(stickyProviderInstanceId)
        : null;
      if (
        !stickyProvider ||
        isProviderUsable(
          findProviderStatus(providerStatuses, stickyProvider, stickyProviderInstanceId),
        )
      ) {
        return;
      }

      const fallbackProvider = resolveAvailableProviderPreference({
        preferredProvider: projectDefaultModelSelection?.provider ?? settings.defaultProvider,
        statuses: providerStatuses,
        providerOrder: settings.providerOrder,
        hiddenProviders: settings.hiddenProviders,
      });
      if (!isProviderUsable(findProviderStatus(providerStatuses, fallbackProvider))) {
        return;
      }

      setModelSelection(
        scopeLocalThread(threadId),
        resolvePreferredComposerModelSelection({
          draft: draft
            ? {
                modelSelectionByProvider: draft.modelSelectionByProvider,
                activeProvider: fallbackProvider,
              }
            : null,
          threadModelSelection: null,
          projectModelSelection: projectDefaultModelSelection,
          defaultProvider: fallbackProvider,
          resolveProviderForInstanceId,
        }),
      );
    };
    const activeThreadSnapshot = createActiveThreadSnapshot(activeThread, projectId);
    const activeDraftThreadSnapshot = createActiveDraftThreadSnapshot(activeDraftThread, projectId);
    const resolveCreationState = (
      targetThreadId: ThreadId,
      draftThread: DraftThreadState | null,
      creationOptions: NewThreadOptions | undefined,
    ) =>
      resolveTerminalThreadCreationState({
        activeDraftThread: activeDraftThreadSnapshot,
        activeThread: activeThreadSnapshot,
        defaultProvider: options?.provider ?? settings.defaultProvider,
        draftComposerState:
          useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(targetThreadId)] ??
          null,
        draftThread,
        options: creationOptions,
        projectDefaultModelSelection,
        projectId,
        resolveProviderForInstanceId,
      });
    // Terminal-first threads need a real orchestration thread immediately so
    // the sidebar can render them as durable rows instead of draft-only routes.
    const createTerminalThread = async (
      threadId: ThreadId,
      creationState: ReturnType<typeof resolveCreationState>,
    ): Promise<void> => {
      const api = readLocalNativeApi();
      if (!api) {
        return;
      }
      await promoteThreadCreate(
        {
          type: "thread.create",
          commandId: newCommandId(),
          threadId,
          projectId,
          title: "New terminal",
          modelSelection: creationState.modelSelection,
          runtimeMode: creationState.runtimeMode,
          interactionMode: creationState.interactionMode,
          envMode: creationState.envMode,
          branch: creationState.branch,
          worktreePath: creationState.worktreePath,
          workingDirectory: creationState.workingDirectory,
          lastKnownPr: creationState.lastKnownPr,
          createdAt: new Date().toISOString(),
        },
        api,
      );
    };
    if (bootstrapPlan.kind === "stored") {
      return (async (): Promise<ThreadId> => {
        if (wantsTemporaryThread) {
          markTemporaryThread(bootstrapPlan.threadId);
        }
        const preservedComposerDraft =
          useComposerDraftStore.getState().draftsByThreadId[
            scopeLocalThread(bootstrapPlan.threadId)
          ] ?? null;
        let resolvedStoredDraftThread: DraftThreadState | null = bootstrapPlan.draftThread;
        const shouldPreserveStoredTerminalContext =
          entryPoint === "terminal" && bootstrapPlan.draftThread.entryPoint === "terminal";
        const draftContextPatch = shouldPreserveStoredTerminalContext
          ? null
          : buildDraftThreadContextPatch(entryPoint, options);
        const creationOptions = shouldPreserveStoredTerminalContext ? undefined : options;
        if (draftContextPatch) {
          setDraftThreadContext(scopeLocalThread(bootstrapPlan.threadId), draftContextPatch);
          resolvedStoredDraftThread = getDraftThread(scopeLocalThread(bootstrapPlan.threadId));
        }
        applyProviderOverride(bootstrapPlan.threadId);
        setProjectDraftThreadId(projectId, scopeLocalThread(bootstrapPlan.threadId), {
          entryPoint,
        });
        restoreComposerDraft(bootstrapPlan.threadId, preservedComposerDraft);
        activateThreadEntryPoint(bootstrapPlan.threadId);
        if (focusedThreadId === bootstrapPlan.threadId) {
          if (entryPoint === "terminal") {
            await createTerminalThread(
              bootstrapPlan.threadId,
              resolveCreationState(
                bootstrapPlan.threadId,
                resolvedStoredDraftThread,
                creationOptions,
              ),
            );
          } else {
            // The unsent chat is already open: the cursor in it shows that the click took.
            requestComposerFocus(bootstrapPlan.threadId);
          }
          return bootstrapPlan.threadId;
        }
        await navigate({
          to: "/$threadId",
          params: { threadId: bootstrapPlan.threadId },
          ...(navigation?.search ? { search: navigation.search } : {}),
        });
        restoreComposerDraft(bootstrapPlan.threadId, preservedComposerDraft);
        if (entryPoint === "terminal") {
          await createTerminalThread(
            bootstrapPlan.threadId,
            resolveCreationState(
              bootstrapPlan.threadId,
              resolvedStoredDraftThread,
              creationOptions,
            ),
          );
        }
        return bootstrapPlan.threadId;
      })();
    }

    if (bootstrapPlan.kind === "route") {
      return (async (): Promise<ThreadId> => {
        if (wantsTemporaryThread) {
          markTemporaryThread(bootstrapPlan.threadId);
        }
        const preservedComposerDraft =
          useComposerDraftStore.getState().draftsByThreadId[
            scopeLocalThread(bootstrapPlan.threadId)
          ] ?? null;
        let resolvedActiveDraftThread: DraftThreadState | null = bootstrapPlan.draftThread;
        const draftContextPatch = buildDraftThreadContextPatch(entryPoint, options);
        if (draftContextPatch) {
          setDraftThreadContext(scopeLocalThread(bootstrapPlan.threadId), draftContextPatch);
          resolvedActiveDraftThread = getDraftThread(scopeLocalThread(bootstrapPlan.threadId));
        }
        applyProviderOverride(bootstrapPlan.threadId);
        setProjectDraftThreadId(projectId, scopeLocalThread(bootstrapPlan.threadId), {
          entryPoint,
        });
        restoreComposerDraft(bootstrapPlan.threadId, preservedComposerDraft);
        activateThreadEntryPoint(bootstrapPlan.threadId);
        if (entryPoint === "terminal") {
          await createTerminalThread(
            bootstrapPlan.threadId,
            resolveCreationState(bootstrapPlan.threadId, resolvedActiveDraftThread, options),
          );
        } else {
          requestComposerFocus(bootstrapPlan.threadId);
        }
        return bootstrapPlan.threadId;
      })();
    }

    return runDraftNavigationOnce(draftNavigationSlotKey(projectId, entryPoint), async (signal) => {
      const threadId = newThreadId();
      if (wantsTemporaryThread) {
        markTemporaryThread(threadId);
      }
      const createdAt = new Date().toISOString();
      const draftSeed = createFreshDraftThreadSeed({
        createdAt,
        entryPoint,
        options,
        defaultEnvMode,
      });
      const containerDefaults = await resolveGroupContainerThreadDefaults({
        projectId,
        entryPoint,
      });
      const committed = await stageDraftNavigation({
        signal,
        // Keep the previous routed draft alive while the destination loads. Replacing the
        // project's primary slot earlier makes the route guard redirect the old URL to Home.
        stage: () => {
          registerDraftThread(scopeLocalThread(threadId), { projectId, ...draftSeed });
          activateThreadEntryPoint(threadId);
          // Seed the draft from the model pinned in Settings, else the sticky (last-used)
          // selection, so a new chat opens without re-picking the model and effort.
          applyUsableStickyState(threadId);
          if (containerDefaults) {
            applyGroupWorkerRoutingDefaults({
              threadId,
              defaults: containerDefaults,
              providerStatuses: providerStatusesReconciled ? providerStatuses : [],
            });
          }
          applyProviderOverride(threadId);
        },
        // Mark the draft-landing navigation as a transition so the new route
        // subtree renders interruptibly and the browser can paint the chat
        // mount loader immediately instead of freezing on the synchronous commit.
        navigate: () =>
          new Promise<void>((resolve, reject) => {
            startTransition(() => {
              navigate({
                to: "/$threadId",
                params: { threadId },
                ...(navigation?.search ? { search: navigation.search } : {}),
              }).then(resolve, reject);
            });
          }),
        // TanStack resolves an older navigate() promise when a newer navigation supersedes it.
        // Verify the committed route before deleting the previous project draft.
        isDestinationActive: () => router.state.location.pathname === `/${threadId}`,
        finalize: () => setProjectDraftThreadId(projectId, scopeLocalThread(threadId), draftSeed),
        rollback: () => {
          clearDraftThread(scopeLocalThread(threadId));
          clearTerminalState(scopeLocalThread(threadId));
          if (wantsTemporaryThread) {
            clearTemporaryThread(threadId);
          }
        },
      });
      if (!committed) {
        return null;
      }
      if (entryPoint === "terminal") {
        await createTerminalThread(
          threadId,
          resolveCreationState(threadId, getDraftThread(scopeLocalThread(threadId)), options),
        );
      }
      return threadId;
    });
  };

  return {
    activeDraftThread,
    activeProjectId,
    activeThread,
    activeContextThreadId: focusedThreadId,
    handleNewThread,
    projects,
    routeThreadId,
  };
}
