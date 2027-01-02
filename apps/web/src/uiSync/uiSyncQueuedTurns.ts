// FILE: uiSyncQueuedTurns.ts
// Purpose: Tells messages queued on other devices from the server's copy of this device's own
//          queue. The copy outlives a restart, while the real queue lives in the composer store.
// Layer: Web sync engine

import type { UiSyncClientPresence, UiSyncQueuedTurnEntry } from "@saint/contracts";

const EMPTY_QUEUE_KEY = "[]";

/**
 * Whether this device's queue differs from the one it last published. No entry means it had none:
 * publishing an empty queue then would erase the server's copy of messages not loaded here yet.
 */
export function queuedTurnsKeyChanged(previousKey: string | undefined, nextKey: string): boolean {
  return (previousKey ?? EMPTY_QUEUE_KEY) !== nextKey;
}

type QueuedTurnsByThreadId = Readonly<Record<string, readonly UiSyncQueuedTurnEntry[]>>;

/**
 * Splits the server's queues. `foreign` is what other connected devices queued: a device that is
 * gone may have sent or dropped its messages since, and nobody can tell. `staleThreadIds` are the
 * threads whose copy holds messages of this device that it no longer has, because they were sent
 * or removed before the server heard of it.
 */
export function reconcileQueuedTurns(input: {
  readonly server: QueuedTurnsByThreadId;
  readonly localIdsByThreadId: ReadonlyMap<string, ReadonlySet<string>>;
  readonly presences: readonly UiSyncClientPresence[];
  /**
   * When each client of the first snapshot was last heard by then. The server lists a client for a
   * while after it is gone, so an earlier id of this device counts as another open window only
   * once it is heard again.
   */
  readonly firstSeenAt: ReadonlyMap<string, string>;
  readonly selfClientId: string;
  /** Ids this app or browser had before a restart. */
  readonly isEarlierSelf: (clientId: string) => boolean;
}): { readonly foreign: QueuedTurnsByThreadId; readonly staleThreadIds: readonly string[] } {
  const present = new Set(input.presences.map((presence) => presence.clientId));
  const connected = new Set(
    input.presences
      .filter(
        ({ clientId, updatedAt }) =>
          !input.isEarlierSelf(clientId) || input.firstSeenAt.get(clientId) !== updatedAt,
      )
      .map((presence) => presence.clientId),
  );
  const isOwn = (clientId: string) =>
    clientId === input.selfClientId || (!present.has(clientId) && input.isEarlierSelf(clientId));
  const foreign: Record<string, readonly UiSyncQueuedTurnEntry[]> = {};
  const staleThreadIds: string[] = [];
  for (const [threadId, turns] of Object.entries(input.server)) {
    const others = turns.filter(
      (turn) => !isOwn(turn.ownerClientId) && connected.has(turn.ownerClientId),
    );
    if (others.length > 0) foreign[threadId] = others;
    const localIds = input.localIdsByThreadId.get(threadId);
    if (turns.some((turn) => isOwn(turn.ownerClientId) && !localIds?.has(turn.id))) {
      staleThreadIds.push(threadId);
    }
  }
  return { foreign, staleThreadIds };
}
