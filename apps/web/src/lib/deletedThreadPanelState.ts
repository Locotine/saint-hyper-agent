// FILE: deletedThreadPanelState.ts
// Purpose: Frees the browser, Computer and device state of threads a host no longer has, also when
//          another window or an agent deleted them.
// Layer: Web orchestration helper
// Exports: forgetMissingThreadPanels, forgettingRemovedThreads

import type { ThreadId } from "@saint/contracts";
import { LOCAL_HOST_ID, scopeThread, type HostId } from "@saint/shared/hostId";

import { useBrowserStateStore } from "../browserStateStore";
import { useComposerDraftStore } from "../composerDraftStore";
import { useComputerStateStore } from "../computerStateStore";
import { blockDeletedThread } from "../deletedThreadGate";
import { useDeviceStateStore } from "../deviceStateStore";
import type { ShellFenceTarget } from "../hosts/shellFence";
import type { HostStore } from "../store";

type ThreadStore = Pick<HostStore, "getState">;

/** Call after the store is updated, so a thread that was deleted and created again keeps its panels. */
export function forgetMissingThreadPanels(
  store: ThreadStore,
  threadIds: ReadonlyArray<ThreadId>,
  hostId: HostId = LOCAL_HOST_ID,
): void {
  for (const threadId of threadIds) {
    const isLive = () =>
      store.getState().threadShellById?.[threadId] !== undefined ||
      useComposerDraftStore.getState().draftThreadsByThreadId[scopeThread(hostId, threadId)] !==
        undefined;
    if (isLive()) continue;
    blockDeletedThread(threadId, isLive);
    useBrowserStateStore.getState().removeThreadState(threadId);
    useComputerStateStore.getState().removeThreadState(threadId);
    useDeviceStateStore.getState().removeThreadState(threadId);
  }
}

/** The host's shell actions, which also free what removed threads leave behind. */
export function forgettingRemovedThreads(store: ThreadStore, hostId?: HostId): ShellFenceTarget {
  return {
    syncServerShellSnapshot: (snapshot) => {
      const previousThreadIds = store.getState().threadIds ?? [];
      store.getState().syncServerShellSnapshot(snapshot);
      forgetMissingThreadPanels(store, previousThreadIds, hostId);
    },
    applyShellEvents: (events) => {
      store.getState().applyShellEvents(events);
      const removed = events.flatMap((event) =>
        event.kind === "thread-removed" ? [event.threadId] : [],
      );
      forgetMissingThreadPanels(store, removed, hostId);
    },
  };
}
