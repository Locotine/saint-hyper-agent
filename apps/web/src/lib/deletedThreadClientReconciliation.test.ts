import { scopeLocalThread } from "@saint/shared/hostId";
// FILE: deletedThreadClientReconciliation.test.ts
// Purpose: Verifies immediate thread-delete UI reconciliation without rendering callers.
// Layer: Web orchestration helper tests

import { ThreadId } from "@saint/contracts";
import { describe, expect, it, vi } from "vitest";
import { useBrowserStateStore } from "../browserStateStore";
import { useComposerDraftStore } from "../composerDraftStore";
import { useDiffRenderModeStore } from "../diffRenderModeStore";
import { useDockExplorerBrowseStore } from "../dockExplorerBrowseStore";
import { useOpenThreadTabsStore } from "../openThreadTabsStore";
import { useRightDockStore } from "../rightDockStore";

import {
  reconcileDeletedThreadFromClient,
  reconcileDeletedThreadsFromClient,
} from "./deletedThreadClientReconciliation";

describe("reconcileDeletedThreadFromClient", () => {
  it("removes the local row and thread-scoped UI state without applying a shell snapshot", async () => {
    const threadId = ThreadId.makeUnsafe("thread-delete");
    const scoped = scopeLocalThread(threadId);
    const removeDeletedThreadFromClientState = vi.fn();
    useDiffRenderModeStore.getState().setModeForThread(scoped, "stacked");
    useRightDockStore.getState().setDockOpen(threadId, true);
    useBrowserStateStore.setState({
      recentHistoryByThreadId: {
        ...useBrowserStateStore.getState().recentHistoryByThreadId,
        [threadId]: [{ url: "https://example.com", title: "Example", tabId: "t1" }],
      },
    });
    useDockExplorerBrowseStore.getState().selectFile(threadId, "README.md");
    useOpenThreadTabsStore.getState().openThreadTab(scoped);
    useComposerDraftStore.getState().setRuntimeMode(scoped, "full-access");

    await reconcileDeletedThreadFromClient({
      threadId,
      removeDeletedThreadFromClientState,
    });

    expect(removeDeletedThreadFromClientState).toHaveBeenCalledOnce();
    expect(removeDeletedThreadFromClientState).toHaveBeenCalledWith(threadId);
    expect(useDiffRenderModeStore.getState().getModeForThread(scoped, "split")).toBe("split");
    expect(useRightDockStore.getState().dockStateByThreadId[threadId]).toBeUndefined();
    expect(useBrowserStateStore.getState().recentHistoryByThreadId[threadId]).toBeUndefined();
    expect(useDockExplorerBrowseStore.getState().browseStateByThreadId[threadId]).toBeUndefined();
    expect(useOpenThreadTabsStore.getState().threadIds).not.toContain(scoped);
    expect(useComposerDraftStore.getState().draftsByThreadId[scoped]).toBeUndefined();
  });

  it("preserves non-empty composer drafts when reconciling a deleted thread", async () => {
    const threadId = ThreadId.makeUnsafe("thread-delete-keep-draft");
    const scoped = scopeLocalThread(threadId);
    useComposerDraftStore.getState().setPrompt(scoped, "unsent user message");

    await reconcileDeletedThreadFromClient({
      threadId,
      removeDeletedThreadFromClientState: vi.fn(),
    });

    expect(useComposerDraftStore.getState().draftsByThreadId[scoped]?.prompt).toBe(
      "unsent user message",
    );
    useComposerDraftStore.getState().clearDraftThread(scoped);
  });
});

describe("reconcileDeletedThreadsFromClient", () => {
  it("deduplicates bulk thread removals without applying a shell snapshot", async () => {
    const threadA = ThreadId.makeUnsafe("thread-delete-a");
    const threadB = ThreadId.makeUnsafe("thread-delete-b");
    const removeDeletedThreadFromClientState = vi.fn();

    await reconcileDeletedThreadsFromClient({
      threadIds: [threadA, threadA, threadB],
      removeDeletedThreadFromClientState,
    });

    expect(removeDeletedThreadFromClientState.mock.calls).toEqual([[threadA], [threadB]]);
  });
});
