// FILE: useRecentViewSwitcher.browser.tsx
// Purpose: Ctrl+Tab lists and opens connected hosts' chats beside this computer's.
// Layer: UI hook test

import { ThreadId } from "@saint/contracts";
import { scopeLocalThread, scopeThread, type HostId } from "@saint/shared/hostId";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

const fixture = vi.hoisted(() => ({ navigate: vi.fn(), threadId: "current" }));
vi.mock("@tanstack/react-router", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tanstack/react-router")>()),
  useNavigate: () => fixture.navigate,
  useParams: (options: { select: (params: { threadId: string }) => unknown }) =>
    options.select({ threadId: fixture.threadId }),
  useSearch: () => ({}),
}));
vi.mock("./useCommittedPathname", () => ({
  useCommittedPathname: () => `/${fixture.threadId}`,
}));

import { hostStores } from "../hosts/hostStores";
import { useRecentViewsStore } from "../recentViewsStore";
import { useStore } from "../store";
import { makeState, makeThread } from "../storeTestFixtures";
import type { SidebarThreadSummary } from "../types";
import { useRecentViewSwitcher } from "./useRecentViewSwitcher";

const HOST = "ssh:0a1b2c3d" as HostId;
const SAME = ThreadId.makeUnsafe("same-id");
const CURRENT = ThreadId.makeUnsafe("current");

function stateWith(threads: Record<string, string>) {
  const thread = makeThread();
  return {
    ...makeState(thread),
    threadsHydrated: true,
    sidebarThreadSummaryById: Object.fromEntries(
      Object.entries(threads).map(([id, title]) => [
        id,
        {
          id: ThreadId.makeUnsafe(id),
          projectId: thread.projectId,
          title,
          modelSelection: thread.modelSelection,
        } as SidebarThreadSummary,
      ]),
    ),
  };
}

let switcher: ReturnType<typeof useRecentViewSwitcher>;
function Probe() {
  switcher = useRecentViewSwitcher({
    activeContextThreadId: ThreadId.makeUnsafe(fixture.threadId),
    activeDraftThread: null,
    projects: [],
  });
  return (
    <ol>
      {switcher.recentViewEntries.map((entry) => (
        <li key={entry.key}>{entry.title}</li>
      ))}
    </ol>
  );
}
const titles = () => [...document.querySelectorAll("li")].map((item) => item.textContent);
const rememberedKeys = () =>
  useRecentViewsStore
    .getState()
    .recentViews.map((view) => (view.kind === "thread" ? view.threadId : view.kind));

const REMEMBERED = [scopeLocalThread(CURRENT), scopeThread(HOST, SAME), scopeLocalThread(SAME)];

beforeEach(() => {
  fixture.navigate.mockReset();
  fixture.threadId = CURRENT;
  useStore.setState(stateWith({ [CURRENT]: "Current", [SAME]: "Local chat" }));
  hostStores.get(HOST).setState(stateWith({ [SAME]: "Host chat" }));
  hostStores.setStatus(HOST, "live");
  useRecentViewsStore.setState({
    recentViews: REMEMBERED.map((threadId) => ({ kind: "thread" as const, threadId })),
  });
});
afterEach(() => hostStores.remove(HOST));

it("lists a live host's chat by its title and opens it by host-qualified id", async () => {
  const screen = await render(
    <QueryClientProvider client={new QueryClient()}>
      <Probe />
    </QueryClientProvider>,
  );
  expect(switcher.openOrAdvanceRecentSwitcher("next")).toBe(true);
  await vi.waitFor(() => expect(titles()).toEqual(["Current", "Host chat", "Local chat"]));
  switcher.commitRecentSwitcherSelection();
  expect(fixture.navigate).toHaveBeenLastCalledWith(
    expect.objectContaining({ params: { threadId: scopeThread(HOST, SAME) } }),
  );

  // The same raw id on this computer is its own entry.
  await vi.waitFor(() => expect(switcher.recentSwitcherState).toBeNull());
  switcher.openOrAdvanceRecentSwitcher("previous");
  await vi.waitFor(() => expect(switcher.recentSwitcherState?.selectedIndex).toBe(2));
  switcher.commitRecentSwitcherSelection();
  expect(fixture.navigate).toHaveBeenLastCalledWith(
    expect.objectContaining({ params: { threadId: SAME } }),
  );
  await screen.unmount();
});

it("skips the chats of a host that is away, and offers them again once it is back", async () => {
  hostStores.setStatus(HOST, "stale");
  const screen = await render(
    <QueryClientProvider client={new QueryClient()}>
      <Probe />
    </QueryClientProvider>,
  );
  switcher.openOrAdvanceRecentSwitcher("next");
  await vi.waitFor(() => expect(titles()).toEqual(["Current", "Local chat"]));
  switcher.commitRecentSwitcherSelection();
  expect(fixture.navigate).toHaveBeenLastCalledWith(
    expect.objectContaining({ params: { threadId: SAME } }),
  );
  expect(rememberedKeys()).toEqual(REMEMBERED);

  hostStores.setStatus(HOST, "live");
  await vi.waitFor(() => expect(switcher.recentSwitcherState).toBeNull());
  switcher.openOrAdvanceRecentSwitcher("next");
  await vi.waitFor(() => expect(titles()).toEqual(["Current", "Host chat", "Local chat"]));

  // Dropping while the list is open takes the row away at once.
  hostStores.setStatus(HOST, "stale");
  await vi.waitFor(() => expect(titles()).toEqual(["Current", "Local chat"]));
  switcher.cancelRecentSwitcher();
  await screen.unmount();
});

it("forgets a chat its live host no longer has", async () => {
  hostStores.get(HOST).setState(stateWith({}));
  const screen = await render(
    <QueryClientProvider client={new QueryClient()}>
      <Probe />
    </QueryClientProvider>,
  );
  switcher.openOrAdvanceRecentSwitcher("next");
  await vi.waitFor(() => expect(titles()).toEqual(["Current", "Local chat"]));
  expect(rememberedKeys()).toEqual([scopeLocalThread(CURRENT), scopeLocalThread(SAME)]);
  await screen.unmount();
});
