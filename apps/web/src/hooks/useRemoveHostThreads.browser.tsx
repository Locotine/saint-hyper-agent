import { ProjectId, ThreadId } from "@saint/contracts";
import { scopeThread, type HostId } from "@saint/shared/hostId";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, expect, it, vi } from "vitest";
import { page } from "vitest/browser";
import { render } from "vitest-browser-react";

import { hostStores } from "~/hosts/hostStores";
import { usePinnedThreadsStore } from "~/pinnedThreadsStore";
import { makeState, makeThread } from "~/storeTestFixtures";

const HOST = "ssh:0a1b2c3f" as HostId;
const OPEN = ThreadId.makeUnsafe("thread-open");
const OTHER = ThreadId.makeUnsafe("thread-other");
const KEPT = ThreadId.makeUnsafe("thread-kept");

const fixture = vi.hoisted(() => ({
  navigate: vi.fn(),
  dispatch: vi.fn(),
  removeWorktree: vi.fn(async () => ({})),
}));
vi.mock("@tanstack/react-router", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tanstack/react-router")>()),
  useNavigate: () => fixture.navigate,
  useRouter: () => ({
    state: { matches: [{ params: { threadId: "ssh:0a1b2c3f~thread-open" } }] },
  }),
}));
vi.mock("~/hosts/hostApi", async (importOriginal) => ({
  ...(await importOriginal<typeof import("~/hosts/hostApi")>()),
  apiFor: () => ({
    orchestration: { dispatchCommand: fixture.dispatch },
    dialogs: { confirm: async () => true },
    git: { removeWorktree: fixture.removeWorktree },
  }),
}));

import { useRemoveHostThreads } from "./useRemoveHostThreads";

const onDone = vi.fn();
function Harness({ action }: { action: "archive" | "delete" }) {
  const removeHostThreads = useRemoveHostThreads();
  return (
    <button
      type="button"
      onClick={() => void removeHostThreads(action, HOST, [OPEN, OTHER]).then(onDone)}
    >
      Run
    </button>
  );
}

async function run(action: "archive" | "delete") {
  const base = makeState(makeThread({ id: OPEN }));
  const summary = (id: ThreadId) => ({
    ...makeThread({ id }),
    projectId: ProjectId.makeUnsafe("project-1"),
  });
  hostStores.get(HOST).setState({
    ...base,
    sidebarThreadSummaryById: {
      [OPEN]: summary(OPEN),
      [OTHER]: summary(OTHER),
      [KEPT]: summary(KEPT),
    } as never,
  });
  usePinnedThreadsStore.setState({ pinnedThreadIds: [scopeThread(HOST, OPEN)] });
  const screen = await render(
    <QueryClientProvider client={new QueryClient()}>
      <Harness action={action} />
    </QueryClientProvider>,
  );
  await page.getByRole("button", { name: "Run" }).click();
  await vi.waitFor(() => expect(onDone).toHaveBeenCalled());
  await screen.unmount();
}

afterEach(() => {
  hostStores.remove(HOST);
  usePinnedThreadsStore.setState({ pinnedThreadIds: [] });
  vi.clearAllMocks();
  fixture.dispatch.mockReset();
});

it("deletes the threads, drops their pins and leaves the open one for a kept chat", async () => {
  await run("delete");
  expect(onDone).toHaveBeenCalledWith([]);
  expect(fixture.dispatch.mock.calls.map(([command]) => [command.type, command.threadId])).toEqual([
    ["thread.delete", OPEN],
    ["thread.delete", OTHER],
  ]);
  expect(usePinnedThreadsStore.getState().pinnedThreadIds).toEqual([]);
  expect(fixture.navigate).toHaveBeenCalledWith({
    to: "/$threadId",
    params: { threadId: scopeThread(HOST, KEPT) },
    replace: true,
  });
});

it("stays on the open chat and reports the error when the host refuses", async () => {
  fixture.dispatch.mockRejectedValue(new Error("busy"));
  await run("archive");
  expect(onDone.mock.calls[0]?.[0]).toHaveLength(2);
  expect(fixture.navigate).not.toHaveBeenCalled();
});
