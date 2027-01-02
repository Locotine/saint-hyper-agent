import { ThreadId, type AutomationListResult } from "@saint/contracts";
import { scopeThread, type HostId } from "@saint/shared/hostId";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, expect, it, vi } from "vitest";
import { page } from "vitest/browser";
import { render } from "vitest-browser-react";

import "../index.css";
import { hostStores } from "~/hosts/hostStores";
import { makeState, makeThread } from "~/storeTestFixtures";
import type { SidebarThreadSummary } from "~/types";

const fixture = vi.hoisted(() => ({ navigate: vi.fn(), automations: vi.fn() }));
vi.mock("@tanstack/react-router", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tanstack/react-router")>()),
  useNavigate: () => fixture.navigate,
  useRouter: () => ({ state: { location: { search: {} } } }),
}));
vi.mock("~/hosts/hostApi", async (importOriginal) => ({
  ...(await importOriginal<typeof import("~/hosts/hostApi")>()),
  apiFor: () => ({ automation: { list: fixture.automations } }),
}));

import { RemoteThreadJumpLabels, readVisibleRemoteThreadIds } from "./remoteThreadNavigation";
import { RemoteThreadRow } from "./RemoteThreadRow";
import { SidebarProvider } from "./ui/sidebar";

const HOST = "ssh:0a1b2c3d" as HostId;
const THREAD = ThreadId.makeUnsafe("thread-remote-row");
const SCOPED = scopeThread(HOST, THREAD);

afterEach(() => hostStores.remove(HOST));

it("offers the shortcut hint, is found by the shortcuts and opens the host's thread", async () => {
  fixture.automations.mockResolvedValue({
    definitions: [],
    runs: [],
    memories: [],
  } satisfies AutomationListResult);
  const thread = makeThread({ id: THREAD, title: "Remote chat" });
  const summary: SidebarThreadSummary = {
    id: THREAD,
    projectId: thread.projectId,
    title: thread.title,
    modelSelection: thread.modelSelection,
    interactionMode: thread.interactionMode,
    branch: null,
    worktreePath: null,
    session: null,
    createdAt: thread.createdAt,
    latestTurn: null,
    latestUserMessageAt: null,
    hasPendingApprovals: false,
    hasPendingUserInput: false,
    hasActionableProposedPlan: false,
    hasLiveTailWork: false,
    pendingBackgroundWorkCount: 0,
  };
  hostStores
    .get(HOST)
    .setState({ ...makeState(thread), sidebarThreadSummaryById: { [THREAD]: summary } });
  const screen = await render(
    <QueryClientProvider client={new QueryClient()}>
      <SidebarProvider>
        <RemoteThreadJumpLabels value={new Map([[SCOPED, "⌘4"]])}>
          <ul>
            <RemoteThreadRow
              hostId={HOST}
              host="build-box"
              thread={{
                id: THREAD,
                title: thread.title,
                state: "idle",
                createdAt: thread.createdAt,
                updatedAt: "",
                children: [],
              }}
              activeThreadParam={null}
            />
          </ul>
        </RemoteThreadJumpLabels>
      </SidebarProvider>
    </QueryClientProvider>,
  );
  await expect.element(page.getByText("⌘4")).toBeInTheDocument();
  expect(readVisibleRemoteThreadIds("project")).toEqual([SCOPED]);
  expect(readVisibleRemoteThreadIds("pinned")).toEqual([]);
  await vi.waitFor(() => expect(fixture.automations).toHaveBeenCalled());
  await page.getByRole("button", { name: "Open Remote chat" }).click();
  expect(fixture.navigate).toHaveBeenCalledWith({
    to: "/$threadId",
    params: { threadId: SCOPED },
  });
  // Two quick taps rename it, as they do for this computer's chats.
  const row = page.getByRole("button", { name: "Open Remote chat" }).element();
  const tap = () =>
    row.dispatchEvent(new PointerEvent("pointerup", { bubbles: true, pointerType: "touch" }));
  tap();
  expect(page.getByRole("dialog").elements()).toHaveLength(0);
  tap();
  await expect.element(page.getByRole("dialog")).toBeVisible();
  await screen.unmount();
});
