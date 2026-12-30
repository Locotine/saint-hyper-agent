// FILE: useTemporaryThreadLifecycle.test.ts
// Purpose: A temporary chat is deleted on the computer that has it when the user leaves it.
// Layer: Web route lifecycle tests

import { ThreadId } from "@saint/contracts";
import { LOCAL_HOST_ID, scopeThread, sshHostId, type HostId } from "@saint/shared/hostId";
import { beforeEach, expect, it, vi } from "vitest";

const mocks = vi.hoisted(() => {
  const api = () => ({
    orchestration: { dispatchCommand: vi.fn(async () => ({ sequence: 1 })) },
    terminal: { close: vi.fn(async () => undefined) },
  });
  return { local: api(), remote: api(), effects: [] as Array<() => void>, refs: [] as object[] };
});
vi.mock("react", async (importOriginal) => {
  let cursor = 0;
  return {
    ...(await importOriginal<typeof import("react")>()),
    useEffect: (effect: () => void) => {
      cursor = 0;
      mocks.effects.push(effect);
    },
    useRef: (value: unknown) => (mocks.refs[cursor++] ??= { current: value }),
    useCallback: (callback: unknown) => callback,
  };
});
vi.mock("../hosts/hostApi", () => ({
  apiFor: (hostId: HostId) => (hostId === "local" ? mocks.local : mocks.remote),
}));
vi.mock("../composerDraftStore", async (importOriginal) =>
  selectable(
    await importOriginal<typeof import("../composerDraftStore")>(),
    "useComposerDraftStore",
  ),
);
vi.mock("../terminalStateStore", async (importOriginal) =>
  selectable(
    await importOriginal<typeof import("../terminalStateStore")>(),
    "useTerminalStateStore",
  ),
);
vi.mock("../splitViewStore", async (importOriginal) =>
  selectable(await importOriginal<typeof import("../splitViewStore")>(), "useSplitViewStore"),
);
vi.mock("../temporaryThreadStore", async (importOriginal) =>
  selectable(
    await importOriginal<typeof import("../temporaryThreadStore")>(),
    "useTemporaryThreadStore",
  ),
);

/** The store read outside a component. */
function selectable<T extends object>(module: T, name: keyof T): T {
  const store = module[name] as unknown as { getState: () => unknown };
  const read = (selector: (state: unknown) => unknown) => selector(store.getState());
  return { ...module, [name]: Object.assign(read, store) };
}

import { hostStores } from "../hosts/hostStores";
import { makeThread } from "../storeTestFixtures";
import { useTemporaryThreadStore } from "../temporaryThreadStore";
import { useTemporaryThreadLifecycle } from "./useTemporaryThreadLifecycle";

const hostA = sshHostId("a1b2c3d4");
const threadId = ThreadId.makeUnsafe("thread-temporary");

function show(openThreadId: ThreadId | null) {
  useTemporaryThreadLifecycle(openThreadId);
  for (const effect of mocks.effects.splice(0)) effect();
}

beforeEach(() => {
  mocks.refs.length = 0;
  vi.clearAllMocks();
  useTemporaryThreadStore.setState({ temporaryThreadIds: {} });
});

it.each([
  { where: "a connected host", hostId: hostA, open: scopeThread(hostA, threadId) as string },
  { where: "this computer", hostId: LOCAL_HOST_ID as HostId, open: threadId as string },
])("deletes a temporary chat on $where when the user leaves it", async ({ hostId, open }) => {
  const thread = makeThread({ id: threadId });
  hostStores.get(hostId).setState({
    threadIds: [threadId],
    threadShellById: { [threadId]: thread as never },
  });
  const [owner, other] =
    hostId === LOCAL_HOST_ID ? [mocks.local, mocks.remote] : [mocks.remote, mocks.local];

  show(open as ThreadId);
  useTemporaryThreadStore.getState().markTemporaryThread(threadId);
  show(open as ThreadId);
  expect(owner.orchestration.dispatchCommand).not.toHaveBeenCalled();

  show(null);
  await vi.waitFor(() =>
    expect(owner.orchestration.dispatchCommand).toHaveBeenCalledWith(
      expect.objectContaining({ type: "thread.delete", threadId }),
    ),
  );
  expect(owner.terminal.close).toHaveBeenCalledWith({ threadId, deleteHistory: true });
  expect(other.orchestration.dispatchCommand).not.toHaveBeenCalled();
  await vi.waitFor(() => expect(useTemporaryThreadStore.getState().temporaryThreadIds).toEqual({}));
});
