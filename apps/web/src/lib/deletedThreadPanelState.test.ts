import {
  type ComputerEvent,
  type DeviceOpenPaneRequestedEvent,
  type ThreadBrowserState,
  type ThreadComputerState,
  type ThreadDeviceState,
  ThreadId,
} from "@saint/contracts";
import { scopeLocalThread } from "@saint/shared/hostId";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

import { useBrowserStateStore } from "../browserStateStore";
import { useComposerDraftStore } from "../composerDraftStore";
import { useComputerStateStore } from "../computerStateStore";
import { useDeviceStateStore } from "../deviceStateStore";
import { useStore } from "../store";
import { makeReadModelThread, makeShellSnapshot } from "../storeTestFixtures";
import { forgettingRemovedThreads } from "./deletedThreadPanelState";

let threadId: ThreadId;
let threadCount = 0;

const shell = forgettingRemovedThreads(useStore);

function removeThread(id = threadId) {
  shell.applyShellEvents([{ kind: "thread-removed", sequence: 1, threadId: id }]);
}

function pushPanelStates(id = threadId) {
  useBrowserStateStore.getState().upsertThreadState({
    threadId: id,
    version: 1,
    open: true,
    activeTabId: "tab",
    tabs: [{ id: "tab", url: "https://example.test/", title: "Example", lastCommittedUrl: null }],
    lastError: null,
  } as unknown as ThreadBrowserState);
  useComputerStateStore
    .getState()
    .upsertThreadState({ threadId: id, version: 1, windows: [] } as unknown as ThreadComputerState);
  useComputerStateStore.getState().recordAction({
    type: "computer.action",
    threadId: id,
  } as unknown as Extract<ComputerEvent, { type: "computer.action" }>);
  useDeviceStateStore.getState().upsertThreadState({
    threadId: id,
    version: 1,
    attachedDeviceUdid: "device",
  } as unknown as ThreadDeviceState);
  useDeviceStateStore
    .getState()
    .queueOpenRequest({ threadId: id } as unknown as DeviceOpenPaneRequestedEvent);
}

function panelStateCount(id = threadId) {
  const browser = useBrowserStateStore.getState();
  const computer = useComputerStateStore.getState();
  const device = useDeviceStateStore.getState();
  return [
    browser.threadStatesByThreadId,
    browser.recentHistoryByThreadId,
    computer.threadStatesByThreadId,
    computer.lastActionByThreadId,
    device.threadStatesByThreadId,
    device.pendingOpenRequests,
  ].filter((record) => Object.hasOwn(record, id)).length;
}

beforeEach(() => {
  threadCount += 1;
  threadId = ThreadId.makeUnsafe(`thread-panels-${threadCount}`);
  const storage = new Map<string, string>();
  vi.stubGlobal("localStorage", {
    getItem: (name: string) => storage.get(name) ?? null,
    setItem: (name: string, value: string) => storage.set(name, value),
    removeItem: (name: string) => storage.delete(name),
  });
});

afterEach(() => {
  useBrowserStateStore.setState(useBrowserStateStore.getInitialState(), true);
  useComputerStateStore.setState(useComputerStateStore.getInitialState(), true);
  useDeviceStateStore.setState(useDeviceStateStore.getInitialState(), true);
  useStore.setState(useStore.getInitialState(), true);
  useComposerDraftStore.setState(useComposerDraftStore.getInitialState(), true);
  vi.unstubAllGlobals();
});

it("drops the panel state of a deleted thread and ignores its late pushes", () => {
  const other = ThreadId.makeUnsafe("thread-panels-other");
  pushPanelStates();
  pushPanelStates(other);
  expect(panelStateCount()).toBe(6);

  removeThread();
  expect(panelStateCount()).toBe(0);

  pushPanelStates();
  expect(panelStateCount()).toBe(0);
  expect(panelStateCount(other)).toBe(6);
});

it("drops browser history left by an earlier run", () => {
  useBrowserStateStore.setState({
    recentHistoryByThreadId: {
      [threadId]: [{ url: "https://example.test/", title: "Example", tabId: "tab" }],
    },
  });
  removeThread();
  expect(panelStateCount()).toBe(0);
});

it("keeps panels when the deleted id is still a draft or was created again", () => {
  pushPanelStates();
  useComposerDraftStore.setState({
    draftThreadsByThreadId: { [scopeLocalThread(threadId)]: {} as never },
  });
  removeThread();
  expect(panelStateCount()).toBe(6);

  useComposerDraftStore.setState({ draftThreadsByThreadId: {} });
  removeThread();
  expect(panelStateCount()).toBe(0);

  useStore.setState({ threadShellById: { [threadId]: {} as never } });
  pushPanelStates();
  expect(panelStateCount()).toBe(6);
});

it("drops what was deleted while the stream was away and keeps archived threads", () => {
  const archived = makeReadModelThread({
    id: threadId,
    archivedAt: "2026-01-01T00:00:00.000Z",
  });
  const gone = ThreadId.makeUnsafe("thread-panels-gone");
  useStore.setState({ threadIds: [threadId, gone] });
  pushPanelStates();
  pushPanelStates(gone);
  shell.syncServerShellSnapshot(makeShellSnapshot(archived));
  expect(panelStateCount()).toBe(6);
  expect(panelStateCount(gone)).toBe(0);
});
