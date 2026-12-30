import { scopeThread } from "@saint/shared/hostId";
import { useHostHandle } from "~/hosts/hostScope";
import { ThreadId } from "@saint/contracts";
import type { RefObject } from "react";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { collapseExpandedComposerCursor, detectComposerTrigger } from "../../composer-logic";
import { resolveComputerControlMode } from "../../computerControlMode";
import { type QueuedComposerTurn, useComposerDraftStore } from "../../composerDraftStore";
import {
  armQueuedComposerSteerGate,
  claimQueuedComposerAutoDispatch,
  clearQueuedComposerAutoDispatchRetry,
  clearQueuedComposerSteerGate,
  getQueuedComposerAutoDispatchRetryDelay,
  getQueuedComposerSteerGate,
  isQueuedComposerAwaitingTurnStart,
  recordQueuedComposerAutoDispatchFailure,
  releaseQueuedComposerAutoDispatch,
  runLockedQueuedComposerAutoDispatch,
  tryBeginQueuedComposerAutoDispatch,
} from "../../lib/queuedComposerDrain";
import { deriveQueuedComposerPause } from "../../lib/queuedComposerPause";
import { derivePhase } from "../../session-logic";
import { getThreadFromState } from "../../threadDerivation";
import { type ChatMessage, type Thread } from "../../types";
import {
  resolveQueuedComposerAutoDispatchHold,
  resolveQueuedSteerGateTransition,
  retargetQueuedTurnToThreadProvider,
  type QueuedSteerGate,
} from "../ChatView.logic";
import { useChatComposerDraft } from "./useChatComposerDraft";
import { useChatLocalDispatch } from "./useChatLocalDispatch";
import { useChatPendingInteractions } from "./useChatPendingInteractions";
import { useComposerReferences } from "./useComposerReferences";
import type { LateComposerSendHandlers } from "./chatSendTypes";
const EMPTY_MESSAGES: ChatMessage[] = [];
interface ChatQueuedTurnsInput {
  threadId: ThreadId;
  queuedComposerTurns: ReturnType<typeof useChatComposerDraft>["queuedComposerTurns"];
  activeThread: Thread | undefined;
  promptRef: ReturnType<typeof useChatComposerDraft>["promptRef"];
  prependComposerDraftContent: ReturnType<
    typeof useChatComposerDraft
  >["prependComposerDraftContent"];
  discardPromptHistoryNavigationForComposerMutation: ReturnType<
    typeof useChatComposerDraft
  >["discardPromptHistoryNavigationForComposerMutation"];
  setDraftThreadContext: ReturnType<typeof useChatComposerDraft>["setDraftThreadContext"];
  updateSelectedComposerSkills: ReturnType<
    typeof useComposerReferences
  >["updateSelectedComposerSkills"];
  updateSelectedComposerMentions: ReturnType<
    typeof useComposerReferences
  >["updateSelectedComposerMentions"];
  setRestoredQueuedSourceProposedPlan: ReturnType<
    typeof useChatComposerDraft
  >["setRestoredQueuedSourceProposedPlan"];
  setComposerDraftModelSelection: ReturnType<
    typeof useChatComposerDraft
  >["setComposerDraftModelSelection"];
  setComposerDraftRuntimeMode: ReturnType<
    typeof useChatComposerDraft
  >["setComposerDraftRuntimeMode"];
  setComposerDraftInteractionMode: ReturnType<
    typeof useChatComposerDraft
  >["setComposerDraftInteractionMode"];
  setComposerDraftComputerControlMode: ReturnType<
    typeof useChatComposerDraft
  >["setComposerDraftComputerControlMode"];
  setComposerDraftComputerControl: ReturnType<
    typeof useChatComposerDraft
  >["setComposerDraftComputerControl"];
  setComposerCursor: ReturnType<typeof useChatComposerDraft>["setComposerCursor"];
  setComposerTrigger: ReturnType<typeof useChatComposerDraft>["setComposerTrigger"];
  scheduleComposerFocus: () => void;
  removeQueuedComposerTurnFromDraft: ReturnType<
    typeof useChatComposerDraft
  >["removeQueuedComposerTurnFromDraft"];
  lateComposerSendHandlersRef: RefObject<LateComposerSendHandlers | null>;
  insertQueuedComposerTurn: ReturnType<typeof useChatComposerDraft>["insertQueuedComposerTurn"];
  phase: ReturnType<typeof derivePhase>;
  localDispatch: ReturnType<typeof useChatLocalDispatch>["localDispatch"];
  isLocalDraftThread: boolean;
  activeLatestTurn: Thread["latestTurn"];
  isConnecting: boolean;
  activePendingApproval: ReturnType<typeof useChatPendingInteractions>["activePendingApproval"];
  hasPendingCacheReview?: boolean;
  activePendingProgress: ReturnType<typeof useChatPendingInteractions>["activePendingProgress"];
  pendingUserInputs: ReturnType<typeof useChatPendingInteractions>["pendingUserInputs"];
  sendInFlightRef: RefObject<boolean>;
  sendPreflightInFlightRef: RefObject<boolean>;
}

export function useChatQueuedTurns({
  threadId,
  queuedComposerTurns,
  activeThread,
  promptRef,
  prependComposerDraftContent,
  discardPromptHistoryNavigationForComposerMutation,
  setDraftThreadContext,
  updateSelectedComposerSkills,
  updateSelectedComposerMentions,
  setRestoredQueuedSourceProposedPlan,
  setComposerDraftModelSelection,
  setComposerDraftRuntimeMode,
  setComposerDraftInteractionMode,
  setComposerDraftComputerControlMode,
  setComposerDraftComputerControl,
  setComposerCursor,
  setComposerTrigger,
  scheduleComposerFocus,
  removeQueuedComposerTurnFromDraft,
  lateComposerSendHandlersRef,
  phase,
  localDispatch,
  isLocalDraftThread,
  activeLatestTurn,
  isConnecting,
  activePendingApproval,
  hasPendingCacheReview: hasPendingCacheReviewInput,
  activePendingProgress,
  pendingUserInputs,
  sendInFlightRef,
  sendPreflightInFlightRef,
}: ChatQueuedTurnsInput) {
  const chatHost = useHostHandle();
  const hasPendingCacheReview =
    hasPendingCacheReviewInput === true || activeThread?.claudeCacheReview != null;
  const queueResumedTurnId = useComposerDraftStore(
    (store) =>
      store.draftsByThreadId[scopeThread(chatHost.hostId, threadId)]?.queueResumedTurnId ?? null,
  );
  const queueStoppedTurnId = useComposerDraftStore(
    (store) =>
      store.draftsByThreadId[scopeThread(chatHost.hostId, threadId)]?.queueStoppedTurnId ?? null,
  );
  // A stop, failure, or usage limit pauses the queue until Resume or a new turn ends normally.
  const queuePause = useMemo(
    () =>
      deriveQueuedComposerPause({
        latestTurn: activeLatestTurn,
        activities: activeThread?.activities ?? [],
        threadError: activeThread?.error,
        queuedTurnCount: queuedComposerTurns.length,
        stoppedTurnId: queueStoppedTurnId,
        resumedTurnId: queueResumedTurnId,
      }),
    [
      activeLatestTurn,
      activeThread?.activities,
      activeThread?.error,
      queueResumedTurnId,
      queueStoppedTurnId,
      queuedComposerTurns.length,
    ],
  );
  const queuedComposerTurnsRef = useRef<QueuedComposerTurn[]>([]);

  const autoDispatchingQueuedTurnRef = useRef(false);

  // Holds queued-composer auto-dispatch through a non-natively-steerable
  // provider steer's interrupt→re-dispatch gap; see
  // resolveQueuedSteerGateTransition. Seed from the shared map so a remount
  // during the interrupt gap still sees the gate the watcher has been holding.

  const [queuedSteerGate, setQueuedSteerGate] = useState<QueuedSteerGate | null>(() =>
    getQueuedComposerSteerGate(threadId),
  );
  // Bumped to re-evaluate auto-dispatch when only non-reactive guards (refs)
  // blocked it; nothing else re-triggers the effect once they reset.
  const [queuedAutoDispatchTick, setQueuedAutoDispatchTick] = useState(0);

  useEffect(() => {
    queuedComposerTurnsRef.current = queuedComposerTurns;
  }, [queuedComposerTurnsRef, queuedComposerTurns]);

  useEffect(() => {
    autoDispatchingQueuedTurnRef.current = false;
  }, [autoDispatchingQueuedTurnRef, threadId]);

  useLayoutEffect(() => {
    claimQueuedComposerAutoDispatch(threadId);
    setQueuedSteerGate(getQueuedComposerSteerGate(threadId));
    return () => {
      releaseQueuedComposerAutoDispatch(threadId);
    };
  }, [setQueuedSteerGate, threadId]);

  const restoreQueuedTurnToComposer = useCallback(
    (queued: QueuedComposerTurn) => {
      if (!activeThread) {
        return;
      }
      const queuedTurn = retargetQueuedTurnToThreadProvider(queued, activeThread);
      const queuedPrompt = queuedTurn.kind === "chat" ? queuedTurn.prompt : queuedTurn.text;
      const chat = queuedTurn.kind === "chat" ? queuedTurn : null;
      // What the user is writing now stays, after the queued text.
      const merged = prependComposerDraftContent(activeThread.id, {
        prompt: queuedPrompt,
        images: chat?.images ?? [],
        files: chat?.files ?? [],
        nonPersistedImageIds: [],
        persistedAttachments: [],
        assistantSelections: chat?.assistantSelections ?? [],
        browserAnnotations: chat?.browserAnnotations ?? [],
        terminalContexts: chat?.terminalContexts ?? [],
        fileComments: chat?.fileComments ?? [],
        pastedTexts: chat?.pastedTexts ?? [],
        pullRequestContexts: chat?.pullRequestContexts ?? [],
        skills: chat?.skills ?? [],
        mentions: chat?.mentions ?? [],
      });
      const nextPrompt = merged.prompt;
      promptRef.current = nextPrompt;
      discardPromptHistoryNavigationForComposerMutation();
      updateSelectedComposerSkills(merged.skills);
      updateSelectedComposerMentions(merged.mentions);
      // Editing a queued turn should recreate the same draft state the user queued.
      setDraftThreadContext(activeThread.id, {
        runtimeMode: queuedTurn.runtimeMode,
        interactionMode: queuedTurn.interactionMode,
        ...(queuedTurn.kind === "chat" ? { envMode: queuedTurn.envMode } : {}),
      });
      // A plan the current text already belongs to stays linked.
      if (chat?.sourceProposedPlan) {
        setRestoredQueuedSourceProposedPlan(activeThread.id, {
          threadId: activeThread.id,
          restoredPrompt: queuedPrompt,
          sourceProposedPlan: chat.sourceProposedPlan,
        });
      }
      setComposerDraftModelSelection(activeThread.id, queuedTurn.modelSelection);
      setComposerDraftRuntimeMode(activeThread.id, queuedTurn.runtimeMode);
      setComposerDraftInteractionMode(activeThread.id, queuedTurn.interactionMode);
      // Restore the frozen switch plus its revocation generation.
      const restoredComputerMode = resolveComputerControlMode(
        queuedTurn.computerControlMode,
        queuedTurn.enableComputerControl,
      );
      setComposerDraftComputerControlMode(activeThread.id, restoredComputerMode, {
        generation: queuedTurn.computerControlGeneration ?? 0,
      });
      setComposerCursor(collapseExpandedComposerCursor(nextPrompt, nextPrompt.length));
      setComposerTrigger(detectComposerTrigger(nextPrompt, nextPrompt.length));
      scheduleComposerFocus();
    },
    [
      promptRef,
      prependComposerDraftContent,
      discardPromptHistoryNavigationForComposerMutation,
      setComposerCursor,
      setComposerTrigger,
      activeThread,
      scheduleComposerFocus,
      setDraftThreadContext,
      setRestoredQueuedSourceProposedPlan,
      setComposerDraftInteractionMode,
      setComposerDraftComputerControlMode,
      setComposerDraftModelSelection,
      setComposerDraftRuntimeMode,
      updateSelectedComposerMentions,
      updateSelectedComposerSkills,
    ],
  );

  const removeQueuedComposerTurn = useCallback(
    (queuedTurnId: string) => {
      removeQueuedComposerTurnFromDraft(threadId, queuedTurnId);
    },
    [removeQueuedComposerTurnFromDraft, threadId],
  );

  const dispatchQueuedComposerTurn = useCallback(
    async (queued: QueuedComposerTurn, dispatchMode: "queue" | "steer"): Promise<boolean> => {
      const thread = getThreadFromState(chatHost.store.getState(), threadId);
      if (hasPendingCacheReview || thread?.claudeCacheReview != null) {
        return false;
      }
      const lateSendHandlers = lateComposerSendHandlersRef.current;
      if (!lateSendHandlers) {
        return false;
      }
      const queuedTurn = thread ? retargetQueuedTurnToThreadProvider(queued, thread) : queued;
      if (queuedTurn.kind === "chat") {
        return lateSendHandlers.send(undefined, dispatchMode, queuedTurn);
      }
      return lateSendHandlers.submitPlanFollowUp({
        text: queuedTurn.text,
        interactionMode: queuedTurn.interactionMode,
        dispatchMode,
        queuedTurn,
      });
    },
    [chatHost, hasPendingCacheReview, lateComposerSendHandlersRef, threadId],
  );

  const onSteerQueuedComposerTurn = useCallback(
    async (queuedTurn: QueuedComposerTurn) => {
      if (
        hasPendingCacheReview ||
        getThreadFromState(chatHost.store.getState(), threadId)?.claudeCacheReview != null
      ) {
        return;
      }
      const queuedTurnForSend = useComposerDraftStore
        .getState()
        .draftsByThreadId[scopeThread(chatHost.hostId, threadId)]?.queuedTurns.find(
          (entry) => entry.id === queuedTurn.id,
        );
      if (!queuedTurnForSend || !tryBeginQueuedComposerAutoDispatch(threadId)) {
        return;
      }
      await runLockedQueuedComposerAutoDispatch({
        threadId,
        run: async () => {
          const succeeded = await dispatchQueuedComposerTurn(queuedTurnForSend, "steer");
          if (succeeded) {
            clearQueuedComposerAutoDispatchRetry(threadId);
            removeQueuedComposerTurnFromDraft(threadId, queuedTurnForSend.id);
            return;
          }
          if (getThreadFromState(chatHost.store.getState(), threadId)?.claudeCacheReview == null) {
            recordQueuedComposerAutoDispatchFailure(threadId, queuedTurnForSend.id);
          }
          setQueuedAutoDispatchTick((tick) => tick + 1);
        },
      });
    },
    [
      chatHost,
      setQueuedAutoDispatchTick,
      dispatchQueuedComposerTurn,
      hasPendingCacheReview,
      removeQueuedComposerTurnFromDraft,
      threadId,
    ],
  );

  const onEditQueuedComposerTurn = useCallback(
    (queuedTurn: QueuedComposerTurn) => {
      removeQueuedComposerTurn(queuedTurn.id);
      restoreQueuedTurnToComposer(queuedTurn);
    },
    [removeQueuedComposerTurn, restoreQueuedTurnToComposer],
  );

  const onResumeQueuedComposerTurns = useCallback(() => {
    if (!queuePause) {
      return;
    }
    useComposerDraftStore
      .getState()
      .resumeQueuedTurns(scopeThread(chatHost.hostId, threadId), queuePause.turnId);
  }, [chatHost, queuePause, threadId]);

  // Edit on the paused notice takes the next queued message back into the composer;
  // the rest stays paused until that message is sent and its turn ends normally.
  const onEditPausedQueuedComposerTurn = useCallback(() => {
    const nextQueuedTurn = queuedComposerTurnsRef.current[0];
    if (nextQueuedTurn) {
      onEditQueuedComposerTurn(nextQueuedTurn);
    }
  }, [onEditQueuedComposerTurn]);

  // Advance/expire the steer gate as the session moves through the
  // interrupt→steered-turn handoff (or fails out of it).
  const sessionErroredForSteerGate = activeThread?.session?.status === "error";
  const activeTurnIdForSteerGate = activeThread?.session?.activeTurnId ?? null;

  useEffect(() => {
    if (!queuedSteerGate) {
      return;
    }
    const transition = resolveQueuedSteerGateTransition({
      gate: queuedSteerGate,
      phase,
      sessionErrored: sessionErroredForSteerGate,
      activeTurnId: activeTurnIdForSteerGate,
      now: Date.now(),
    });
    if (transition.kind === "clear") {
      setQueuedSteerGate(null);
      clearQueuedComposerSteerGate(threadId);
      return;
    }
    if (
      transition.gate.sawInterruptGap !== queuedSteerGate.sawInterruptGap ||
      transition.gate.gapStartedAt !== queuedSteerGate.gapStartedAt ||
      transition.gate.armedActiveTurnId !== queuedSteerGate.armedActiveTurnId
    ) {
      setQueuedSteerGate(transition.gate);
      armQueuedComposerSteerGate(threadId, transition.gate);
      return;
    }
    if (transition.expiresInMs === null) {
      return;
    }
    const timer = window.setTimeout(() => {
      setQueuedSteerGate(null);
      clearQueuedComposerSteerGate(threadId);
    }, transition.expiresInMs);
    return () => window.clearTimeout(timer);
  }, [
    setQueuedSteerGate,
    activeTurnIdForSteerGate,
    phase,
    queuedSteerGate,
    sessionErroredForSteerGate,
    threadId,
  ]);

  // A server thread that has never run (a side chat created with its first question queued) has
  // no session yet, which reads as "disconnected"; its first send is the normal start, not a
  // reconnect to wait for, so it drains like a draft does.
  const isUnstartedThread =
    !isLocalDraftThread &&
    activeThread != null &&
    activeThread.session == null &&
    activeThread.messages.length === 0 &&
    activeLatestTurn == null;

  const isQueuePaused = queuePause !== null;

  useEffect(() => {
    if (hasPendingCacheReview) {
      clearQueuedComposerAutoDispatchRetry(threadId);
      return;
    }
    if (
      isQueuePaused ||
      isQueuedComposerAwaitingTurnStart(threadId) ||
      resolveQueuedComposerAutoDispatchHold({
        localDispatch,
        // A mini-composer submission queues the first turn before the draft has a session.
        phase: isLocalDraftThread || isUnstartedThread ? "ready" : phase,
        latestTurn: activeLatestTurn,
        session: activeThread?.session ?? null,
        messages: activeThread?.messages ?? EMPTY_MESSAGES,
        isConnecting,
        queuedSteerGate: getQueuedComposerSteerGate(threadId) ?? queuedSteerGate,
        hasPendingApproval: activePendingApproval !== null,
        hasPendingProgress: activePendingProgress !== null,
        hasPendingUserInput: pendingUserInputs.length > 0,
        queuedTurnCount: queuedComposerTurns.length,
        threadError: activeThread?.error,
        now: Date.now(),
      })
    ) {
      return;
    }
    if (
      autoDispatchingQueuedTurnRef.current ||
      sendInFlightRef.current ||
      sendPreflightInFlightRef.current
    ) {
      // These guards are refs, so nothing re-triggers this effect once they
      // reset; poll until the in-flight send settles instead of leaving the
      // queue stuck at the end of a turn.
      const timer = window.setTimeout(() => setQueuedAutoDispatchTick((tick) => tick + 1), 250);
      return () => window.clearTimeout(timer);
    }
    const nextQueuedTurn = queuedComposerTurns[0];
    if (!nextQueuedTurn) {
      return;
    }
    const retryDelay = getQueuedComposerAutoDispatchRetryDelay(threadId, nextQueuedTurn.id);
    if (retryDelay === null) {
      return;
    }
    if (retryDelay !== undefined && retryDelay > 0) {
      const timer = window.setTimeout(
        () => setQueuedAutoDispatchTick((tick) => tick + 1),
        retryDelay,
      );
      return () => window.clearTimeout(timer);
    }
    if (!tryBeginQueuedComposerAutoDispatch(threadId)) {
      // The watcher already owns this thread's queue head (background drain
      // started before this ChatView claimed). Poll until that send settles.
      const timer = window.setTimeout(() => setQueuedAutoDispatchTick((tick) => tick + 1), 250);
      return () => window.clearTimeout(timer);
    }
    autoDispatchingQueuedTurnRef.current = true;
    void runLockedQueuedComposerAutoDispatch({
      threadId,
      run: async () => {
        const succeeded = await dispatchQueuedComposerTurn(nextQueuedTurn, "queue");
        if (succeeded) {
          clearQueuedComposerAutoDispatchRetry(threadId);
          removeQueuedComposerTurnFromDraft(threadId, nextQueuedTurn.id);
          return;
        }
        if (getThreadFromState(chatHost.store.getState(), threadId)?.claudeCacheReview == null) {
          recordQueuedComposerAutoDispatchFailure(threadId, nextQueuedTurn.id);
        }
        setQueuedAutoDispatchTick((tick) => tick + 1);
      },
      onSettled: () => {
        autoDispatchingQueuedTurnRef.current = false;
      },
    });
  }, [
    chatHost,
    autoDispatchingQueuedTurnRef,
    setQueuedAutoDispatchTick,
    sendInFlightRef,
    sendPreflightInFlightRef,
    activeLatestTurn,
    activePendingApproval,
    activePendingProgress,
    activeThread?.error,
    activeThread?.messages,
    activeThread?.session,
    dispatchQueuedComposerTurn,
    hasPendingCacheReview,
    isConnecting,
    isLocalDraftThread,
    isQueuePaused,
    isUnstartedThread,
    localDispatch,
    pendingUserInputs.length,
    phase,
    queuedAutoDispatchTick,
    queuedComposerTurns,
    queuedSteerGate,
    removeQueuedComposerTurnFromDraft,
    threadId,
  ]);
  return {
    setQueuedSteerGate,
    removeQueuedComposerTurn,
    onSteerQueuedComposerTurn,
    onEditQueuedComposerTurn,
    queuePause,
    onResumeQueuedComposerTurns,
    onEditPausedQueuedComposerTurn,
  };
}
