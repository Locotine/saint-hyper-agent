// FILE: threadPrewarmIntent.ts
// Purpose: Loads the one chat the user is about to open, on this computer or a connected host, as
//          soon as the pointer rests on its row or tab, so it is there when the click lands.
// Layer: Web subscription utility
// Exports: createThreadPrewarmIntent, useThreadPrewarmIntent

import type { ThreadId } from "@saint/contracts";
import {
  LOCAL_HOST_ID,
  scopeThread,
  unscopeThread,
  type HostId,
  type ScopedThreadId,
} from "@saint/shared/hostId";
import { type QueryClient, useQueryClient } from "@tanstack/react-query";

import {
  holdHostThreadDetail,
  releaseRemoteHostThreadDetail,
  retainRemoteHostThreadDetail,
} from "./hosts/hostThreadDetail";
import { createThreadDetailPrewarmController } from "./threadDetailPrewarm";
import { retainThreadDetailSubscription } from "./threadDetailSubscriptionRetention";

/** Long enough that a pointer crossing the list loads nothing, short enough to beat the click. */
export const THREAD_PREWARM_HOVER_MS = 90;

export interface ThreadPrewarmIntent {
  /** The user is opening this thread: load it now. */
  readonly prewarm: (hostId: HostId, threadId: ThreadId) => void;
  readonly onPointerEnter: (
    event: { readonly pointerType: string },
    hostId: HostId,
    threadId: ThreadId,
  ) => void;
  readonly onPointerLeave: () => void;
}

export function createThreadPrewarmIntent(
  retain: (hostId: HostId, threadId: ThreadId) => () => void,
): ThreadPrewarmIntent {
  // Unlike a speculative prewarm of many rows, this loads threads that have no cached detail too:
  // it is one at a time, and moving on to the next one drops it.
  const controller = createThreadDetailPrewarmController({
    retainThreadDetailSubscription: (key) => {
      const ref = unscopeThread(key as unknown as ScopedThreadId);
      return retain(ref.hostId, ref.threadId);
    },
    canPrewarmThreadDetail: () => true,
    maxRetainedThreads: 1,
  });
  let hoverTimer: ReturnType<typeof setTimeout> | null = null;
  const cancelHover = () => {
    if (hoverTimer !== null) clearTimeout(hoverTimer);
    hoverTimer = null;
  };
  const prewarm = (hostId: HostId, threadId: ThreadId) => {
    cancelHover();
    controller.prewarmThreadDetails([scopeThread(hostId, threadId) as unknown as ThreadId]);
  };
  return {
    prewarm,
    onPointerEnter: (event, hostId, threadId) => {
      cancelHover();
      // A finger has no hover: its press already opens the thread.
      if (event.pointerType === "touch") return;
      hoverTimer = setTimeout(() => prewarm(hostId, threadId), THREAD_PREWARM_HOVER_MS);
    },
    onPointerLeave: cancelHover,
  };
}

// One per app, not per row or list: together they still load a single thread ahead.
const intentByQueryClient = new WeakMap<QueryClient, ThreadPrewarmIntent>();

export function useThreadPrewarmIntent(): ThreadPrewarmIntent {
  const queryClient = useQueryClient();
  let intent = intentByQueryClient.get(queryClient);
  if (!intent) {
    intent = createThreadPrewarmIntent((hostId, threadId) => {
      if (hostId === LOCAL_HOST_ID) return retainThreadDetailSubscription(threadId);
      retainRemoteHostThreadDetail(hostId, threadId);
      const releaseStream = holdHostThreadDetail(queryClient, hostId, threadId);
      return () => {
        releaseStream();
        releaseRemoteHostThreadDetail(hostId, threadId);
      };
    });
    intentByQueryClient.set(queryClient, intent);
  }
  return intent;
}
