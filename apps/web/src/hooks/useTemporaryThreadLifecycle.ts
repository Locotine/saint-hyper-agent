// FILE: useTemporaryThreadLifecycle.ts
// Purpose: Deletes temporary threads when focus leaves them.
// Layer: Web route lifecycle hook
// Exports: useTemporaryThreadLifecycle

import type { ThreadId } from "@saint/contracts";
import { scopeLocalThread, unscopeThread } from "@saint/shared/hostId";
import { useEffect, useRef } from "react";
import { useComposerDraftStore } from "../composerDraftStore";
import { hostHandle } from "../hosts/hostScope";
import { reconcileDeletedThreadFromClient } from "../lib/deletedThreadClientReconciliation";
import { resolveTemporaryThreadIdToDelete } from "../lib/temporaryThread";
import { newCommandId } from "../lib/utils";
import { useSplitViewStore } from "../splitViewStore";
import { useTemporaryThreadStore } from "../temporaryThreadStore";
import { useTerminalStateStore } from "../terminalStateStore";
import { getThreadFromState } from "../threadDerivation";

/** The marker store holds bare ids; the open chat of a connected host has a host-qualified one. */
function bareThreadId(threadId: ThreadId): ThreadId {
  return unscopeThread(scopeLocalThread(threadId)).threadId;
}

export function useTemporaryThreadLifecycle(activeThreadId: ThreadId | null): void {
  const clearDraftThread = useComposerDraftStore((store) => store.clearDraftThread);
  const clearTerminalState = useTerminalStateStore((store) => store.clearTerminalState);
  const removeThreadFromSplitViews = useSplitViewStore((store) => store.removeThreadFromSplitViews);
  const temporaryThreadIds = useTemporaryThreadStore((store) => store.temporaryThreadIds);
  const clearTemporaryThread = useTemporaryThreadStore((store) => store.clearTemporaryThread);
  const initialDraftIsTemporary = useComposerDraftStore(
    (store) =>
      activeThreadId !== null &&
      store.draftThreadsByThreadId[scopeLocalThread(activeThreadId)]?.isTemporary === true,
  );
  const previousThreadStateRef = useRef<{
    threadId: ThreadId | null;
    wasTemporary: boolean;
  }>({
    threadId: activeThreadId,
    wasTemporary:
      (activeThreadId ? temporaryThreadIds[bareThreadId(activeThreadId)] === true : false) ||
      initialDraftIsTemporary,
  });
  const disposingThreadIdsRef = useRef<Set<ThreadId>>(new Set());

  useEffect(() => {
    const previousThreadState = previousThreadStateRef.current;
    const draftThreadsByThreadId = useComposerDraftStore.getState().draftThreadsByThreadId;
    previousThreadStateRef.current = {
      threadId: activeThreadId,
      wasTemporary: activeThreadId
        ? temporaryThreadIds[bareThreadId(activeThreadId)] === true ||
          draftThreadsByThreadId[scopeLocalThread(activeThreadId)]?.isTemporary === true
        : false,
    };

    const temporaryThreadId = resolveTemporaryThreadIdToDelete({
      previousThreadId: previousThreadState.threadId,
      nextThreadId: activeThreadId,
      previousThreadWasTemporary: previousThreadState.wasTemporary,
      draftThreadsByThreadId,
    });
    if (!temporaryThreadId || disposingThreadIdsRef.current.has(temporaryThreadId)) {
      return;
    }

    disposingThreadIdsRef.current.add(temporaryThreadId);
    void disposeTemporaryThread({
      temporaryThreadId,
      disposingThreadIds: disposingThreadIdsRef.current,
      clearDraftThread: (threadId) => clearDraftThread(scopeLocalThread(threadId)),
      clearTerminalState: (threadId) => clearTerminalState(scopeLocalThread(threadId)),
      removeThreadFromSplitViews: (threadId) => {
        const ref = unscopeThread(scopeLocalThread(threadId));
        removeThreadFromSplitViews(ref.hostId, ref.threadId);
      },
      clearTemporaryThread,
    });
  }, [
    activeThreadId,
    clearDraftThread,
    clearTerminalState,
    clearTemporaryThread,
    removeThreadFromSplitViews,
    temporaryThreadIds,
  ]);
}

// Module-level so the try/finally stays outside the compiled hook body —
// React Compiler does not yet support try/finally and would otherwise skip
// optimizing the whole hook.
async function disposeTemporaryThread(input: {
  temporaryThreadId: ThreadId;
  disposingThreadIds: Set<ThreadId>;
  clearDraftThread: (threadId: ThreadId) => void;
  clearTerminalState: (threadId: ThreadId) => void;
  removeThreadFromSplitViews: (threadId: ThreadId) => void;
  clearTemporaryThread: (threadId: ThreadId) => void;
}): Promise<void> {
  const { temporaryThreadId } = input;
  try {
    const { hostId, threadId } = unscopeThread(scopeLocalThread(temporaryThreadId));
    const host = hostHandle(hostId);
    const api = host.api();
    const serverThread = getThreadFromState(host.store.getState(), threadId) ?? null;

    if (api) {
      if (serverThread?.session && serverThread.session.status !== "closed") {
        await api.orchestration
          .dispatchCommand({
            type: "thread.session.stop",
            commandId: newCommandId(),
            threadId,
            createdAt: new Date().toISOString(),
          })
          .catch(() => undefined);
      }

      await api.terminal.close({ threadId, deleteHistory: true }).catch(() => undefined);

      if (serverThread) {
        const deletedOnServer = await api.orchestration
          .dispatchCommand({
            type: "thread.delete",
            commandId: newCommandId(),
            threadId,
          })
          .then(() => true)
          .catch(() => false);
        if (deletedOnServer) {
          void reconcileDeletedThreadFromClient({
            threadId: temporaryThreadId,
            removeDeletedThreadFromClientState: () =>
              host.store.getState().removeDeletedThreadFromClientState(threadId),
          });
        }
      }
    }

    input.clearDraftThread(temporaryThreadId);
    input.clearTerminalState(temporaryThreadId);
    input.removeThreadFromSplitViews(temporaryThreadId);
    input.clearTemporaryThread(threadId);
  } finally {
    input.disposingThreadIds.delete(temporaryThreadId);
  }
}
