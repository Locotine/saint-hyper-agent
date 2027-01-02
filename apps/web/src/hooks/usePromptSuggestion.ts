// FILE: usePromptSuggestion.ts
// Purpose: Asks the chat's host what the user will likely write next, once per finished turn.
// Layer: React hook
// Exports: usePromptSuggestion, shouldAskForSuggestion

import type { ThreadId, TurnId } from "@saint/contracts";
import { useEffect, useSyncExternalStore } from "react";

import { useHostHandle } from "~/hosts/hostScope";
import { serverNowMs } from "../lib/serverClock";

/** Lets a queued message or the next goal turn start first. */
const SETTLE_MS = 1_500;
/** Opening an old chat must not spend tokens. */
const FRESH_MS = 5 * 60_000;
const MAX_KEPT = 50;

/** By host, thread and turn, so that coming back to a chat asks nothing again. */
const suggestionByTurn = new Map<string, string | null>();
const listeners = new Set<() => void>();

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export function shouldAskForSuggestion(input: {
  readonly turn: { readonly state: string; readonly completedAt: string | null } | null;
  readonly now: number;
}): boolean {
  if (input.turn?.state !== "completed" || !input.turn.completedAt) return false;
  return input.now - Date.parse(input.turn.completedAt) < FRESH_MS;
}

export function usePromptSuggestion(input: {
  readonly threadId: ThreadId;
  readonly turn: {
    readonly turnId: TurnId;
    readonly state: string;
    readonly completedAt: string | null;
  } | null;
  /** The setting is on, and an empty composer is all that waits in this chat. */
  readonly enabled: boolean;
}): string | null {
  const chatHost = useHostHandle();
  const { threadId, turn, enabled } = input;
  const turnState = turn?.state ?? null;
  const completedAt = turn?.completedAt ?? null;
  const key = turn ? `${chatHost.hostId}\n${threadId}\n${turn.turnId}` : null;
  // A plain read of the map during render would be memoized by React Compiler and stay empty.
  const suggestion = useSyncExternalStore(subscribe, () =>
    key ? (suggestionByTurn.get(key) ?? null) : null,
  );

  useEffect(() => {
    if (!enabled || !key || !turnState || suggestionByTurn.has(key)) return;
    if (!shouldAskForSuggestion({ turn: { state: turnState, completedAt }, now: serverNowMs() })) {
      return;
    }
    const timer = window.setTimeout(() => {
      const api = chatHost.api();
      if (!api || suggestionByTurn.has(key)) return;
      // Taken now, so that typing and clearing the composer does not ask twice.
      suggestionByTurn.set(key, null);
      for (const oldest of suggestionByTurn.keys()) {
        if (suggestionByTurn.size <= MAX_KEPT) break;
        suggestionByTurn.delete(oldest);
      }
      // A host with an older Saint does not know the method, and a failure is no news to the
      // user: either way the composer stays as it is.
      void api.server.generatePromptSuggestion({ threadId }).then(
        (answer) => {
          suggestionByTurn.set(key, answer.suggestion);
          for (const listener of listeners) listener();
        },
        () => undefined,
      );
    }, SETTLE_MS);
    return () => window.clearTimeout(timer);
  }, [chatHost, completedAt, enabled, key, threadId, turnState]);

  return enabled ? suggestion : null;
}
