// FILE: unsentMessageRecovery.ts
// Purpose: Settles a message that left the composer without a known outcome, such as when the
//          page reloaded while offline. The server is asked once whether it has the message;
//          if not, the text returns to the composer. It is never sent again on its own.
// Exports: recoverUnsentMessage

import type { MessageId, NativeApi, ThreadId } from "@saint/contracts";
import { scopeThread, type HostId } from "@saint/shared/hostId";

import { useComposerDraftStore } from "../composerDraftStore";
import { getActiveComposerSend } from "./composerSendOwnership";

const RETRY_DELAY_MS = 2_000;

function wait(ms: number, signal: AbortSignal): Promise<void> {
  return new Promise((resolve) => {
    const timer = setTimeout(done, ms);
    function done() {
      clearTimeout(timer);
      signal.removeEventListener("abort", done);
      resolve();
    }
    signal.addEventListener("abort", done, { once: true });
  });
}

export async function recoverUnsentMessage(input: {
  readonly hostId: HostId;
  readonly threadId: ThreadId;
  readonly messageId: MessageId;
  readonly api: Pick<NativeApi["orchestration"], "getThreadDetailSnapshot">;
  readonly signal: AbortSignal;
  readonly retryDelayMs?: number;
}): Promise<void> {
  const { threadId, messageId, signal } = input;
  const draftKey = scopeThread(input.hostId, threadId);
  const isPending = () =>
    !signal.aborted &&
    useComposerDraftStore.getState().draftsByThreadId[draftKey]?.unsentMessage?.messageId ===
      messageId;

  while (isPending()) {
    // A running send settles its own message.
    const activeSend = getActiveComposerSend(threadId);
    if (activeSend) {
      await activeSend.catch(() => false);
      continue;
    }
    try {
      const snapshot = await input.api.getThreadDetailSnapshot({ threadId });
      if (!isPending() || getActiveComposerSend(threadId)) continue;
      const drafts = useComposerDraftStore.getState();
      if (snapshot?.thread.messages.some((message) => message.id === messageId)) {
        drafts.forgetUnsentMessage(draftKey, messageId);
      } else {
        drafts.restoreUnsentMessage(draftKey, messageId);
      }
    } catch {
      // No answer yet: keep the message stored and ask again.
      await wait(input.retryDelayMs ?? RETRY_DELAY_MS, signal);
    }
  }
}
