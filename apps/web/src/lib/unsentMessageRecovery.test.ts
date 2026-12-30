import { MessageId, ThreadId, type NativeApi } from "@saint/contracts";
import { LOCAL_HOST_ID, scopeLocalThread } from "@saint/shared/hostId";
import { beforeEach, describe, expect, it, vi } from "vitest";

import {
  partializeComposerDraftStoreState,
  toHydratedThreadDraft,
} from "../composerDraftPersistence";
import { useComposerDraftStore } from "../composerDraftStore";
import { runComposerSendOnce } from "./composerSendOwnership";
import { recoverUnsentMessage } from "./unsentMessageRecovery";

type SnapshotApi = Pick<NativeApi["orchestration"], "getThreadDetailSnapshot">;
type Snapshot = Awaited<ReturnType<SnapshotApi["getThreadDetailSnapshot"]>>;

const threadId = ThreadId.makeUnsafe("thread-unsent");
const key = scopeLocalThread(threadId);
const messageId = MessageId.makeUnsafe("message-unsent");
const drafts = () => useComposerDraftStore.getState();
const draft = () => drafts().draftsByThreadId[key];

const snapshotWith = (...ids: string[]) =>
  ({ thread: { messages: ids.map((id) => ({ id })) } }) as unknown as Snapshot;

function send(prompt: string): void {
  drafts().setPrompt(key, prompt);
  drafts().clearComposerContent(key, { keepUnsent: { messageId, prompt } });
}

function recover(getThreadDetailSnapshot: () => Promise<Snapshot>, signal?: AbortSignal) {
  return recoverUnsentMessage({
    hostId: LOCAL_HOST_ID,
    threadId,
    messageId,
    api: { getThreadDetailSnapshot } as SnapshotApi,
    signal: signal ?? new AbortController().signal,
    retryDelayMs: 1,
  });
}

/** What a reload leaves: only what was written to storage. */
function reload(): void {
  const persisted = JSON.parse(JSON.stringify(partializeComposerDraftStoreState(drafts())));
  useComposerDraftStore.setState({
    draftsByThreadId: { [key]: toHydratedThreadDraft(key, persisted.draftsByThreadId[key]) },
  });
}

const content = (prompt: string) => ({
  prompt,
  images: [],
  files: [],
  nonPersistedImageIds: [],
  persistedAttachments: [],
  assistantSelections: [],
  browserAnnotations: [],
  terminalContexts: [],
  fileComments: [],
  pastedTexts: [],
  pullRequestContexts: [],
  skills: [],
  mentions: [],
});

describe("a queued message that is edited", () => {
  beforeEach(() => {
    useComposerDraftStore.setState({ draftsByThreadId: {} });
  });

  it("goes in front of the user's own text, also while prompt history shows another", () => {
    drafts().setPrompt(key, "my own text");
    expect(drafts().prependComposerContent(key, content("queued")).prompt).toBe(
      "queued\n\nmy own text",
    );
    drafts().setPromptHistorySavedDraft(key, content("kept text"));
    drafts().setPrompt(key, "an old prompt");
    drafts().prependComposerContent(key, content("queued"));
    expect(draft()?.prompt).toBe("queued\n\nkept text");
    expect(draft()?.promptHistorySavedDraft).toBeNull();
  });
});

describe("unsent message recovery", () => {
  beforeEach(() => {
    useComposerDraftStore.setState({ draftsByThreadId: {} });
  });

  it("gives back a message the server never got, after a reload", async () => {
    send("written while offline");
    expect(draft()?.prompt).toBe("");
    reload();
    await recover(async () => snapshotWith("another-message"));
    expect(draft()?.prompt).toBe("written while offline");
    expect(draft()?.unsentMessage).toBeNull();
  });

  it("gives back the first message of a chat the server does not know", async () => {
    send("first message");
    reload();
    await recover(async () => null);
    expect(draft()?.prompt).toBe("first message");
  });

  it("does not hand back a message the server has", async () => {
    send("already delivered");
    reload();
    await recover(async () => snapshotWith(messageId));
    expect(draft()).toBeUndefined();
  });

  it("puts the message in front of what was typed since", async () => {
    send("earlier");
    drafts().setPrompt(key, "typed since");
    await recover(async () => snapshotWith());
    expect(draft()?.prompt).toBe("earlier\n\ntyped since");
  });

  it("keeps the message until the server answers", async () => {
    send("wait for me");
    const ask = vi
      .fn<() => Promise<Snapshot>>()
      .mockRejectedValueOnce(new Error("offline"))
      .mockImplementationOnce(async () => {
        expect(draft()?.unsentMessage?.content.prompt).toBe("wait for me");
        return snapshotWith();
      });
    await recover(ask);
    expect(ask).toHaveBeenCalledTimes(2);
    expect(draft()?.prompt).toBe("wait for me");
  });

  it("leaves a running send to settle its own message", async () => {
    send("still going");
    let finish!: () => void;
    const running = runComposerSendOnce(threadId, async () => {
      await new Promise<void>((resolve) => {
        finish = resolve;
      });
      drafts().forgetUnsentMessage(key, messageId);
      return true;
    });
    const ask = vi.fn(async () => snapshotWith());
    const recovery = recover(ask);
    await Promise.resolve();
    finish();
    await Promise.all([running, recovery]);
    expect(ask).not.toHaveBeenCalled();
    expect(draft()).toBeUndefined();
  });

  it("stops asking once the chat is closed, and keeps the message", async () => {
    send("closed chat");
    const controller = new AbortController();
    await recover(async () => {
      controller.abort();
      throw new Error("offline");
    }, controller.signal);
    expect(draft()?.unsentMessage?.messageId).toBe(messageId);
  });
});
