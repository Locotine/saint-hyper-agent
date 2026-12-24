import { ThreadId } from "@saint/contracts";
import type { HostId } from "@saint/shared/hostId";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, describe, expect, it, vi } from "vitest";
import { page, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import "../index.css";
import { HostScope } from "~/hosts/hostScope";
import { hostStores } from "~/hosts/hostStores";
import { makeState, makeThread } from "~/storeTestFixtures";
import type { SidebarThreadSummary } from "~/types";

const fixture = vi.hoisted(() => ({ navigate: vi.fn(), dispatch: vi.fn() }));
vi.mock("@tanstack/react-router", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tanstack/react-router")>()),
  useNavigate: () => fixture.navigate,
}));
vi.mock("~/hooks/useOpenThreadTabs", async (importOriginal) => ({
  ...(await importOriginal<typeof import("~/hooks/useOpenThreadTabs")>()),
  useReadRouteThreadId: () => () => null,
}));
vi.mock("~/hosts/hostApi", async (importOriginal) => ({
  ...(await importOriginal<typeof import("~/hosts/hostApi")>()),
  apiFor: () => ({
    orchestration: { dispatchCommand: fixture.dispatch },
    dialogs: { confirm: async () => true },
  }),
}));

import { ReactContextMenuHost } from "./ReactContextMenu";
import { useRemoteThreadMenu } from "./useRemoteThreadMenu";

const HOST = "ssh:0a1b2c3e" as HostId;
const THREAD = ThreadId.makeUnsafe("thread-remote-menu");
const HOST_THREAD = makeThread({ id: THREAD, title: "Remote chat" });
const SUMMARY: SidebarThreadSummary = {
  id: THREAD,
  projectId: HOST_THREAD.projectId,
  title: HOST_THREAD.title,
  modelSelection: HOST_THREAD.modelSelection,
  interactionMode: HOST_THREAD.interactionMode,
  branch: null,
  worktreePath: null,
  session: null,
  createdAt: HOST_THREAD.createdAt,
  latestTurn: null,
  latestUserMessageAt: null,
  hasPendingApprovals: false,
  hasPendingUserInput: false,
  hasActionableProposedPlan: false,
  hasLiveTailWork: false,
  pendingBackgroundWorkCount: 0,
};

const onExtraAction = vi.fn();
const onRemoved = vi.fn();

function Harness() {
  const menu = useRemoteThreadMenu({ hostId: HOST, host: "build-box" });
  return (
    <>
      <button
        type="button"
        onClick={() =>
          void menu.openMenu(
            THREAD,
            { x: 20, y: 20 },
            {
              extraItems: [{ id: "close-tab", label: "Close tab" }],
              onExtraAction,
              onRemoved,
            },
          )
        }
      >
        Open menu
      </button>
      {menu.dialogs}
      <ReactContextMenuHost />
    </>
  );
}

const screens: Awaited<ReturnType<typeof render>>[] = [];

async function openMenu() {
  hostStores
    .get(HOST)
    .setState({ ...makeState(HOST_THREAD), sidebarThreadSummaryById: { [THREAD]: SUMMARY } });
  screens.push(
    await render(
      <QueryClientProvider client={new QueryClient()}>
        <HostScope hostId={HOST}>
          <Harness />
        </HostScope>
      </QueryClientProvider>,
    ),
  );
  await page.getByRole("button", { name: "Open menu" }).click();
  await expect.element(page.getByRole("menuitem", { name: "Close tab" })).toBeVisible();
}

describe("useRemoteThreadMenu", () => {
  afterEach(async () => {
    // The open menu lives in a module store; settle it so the next test starts closed.
    await userEvent.keyboard("{Escape}");
    for (const screen of screens.splice(0)) await screen.unmount();
    hostStores.remove(HOST);
    vi.clearAllMocks();
  });

  it("offers this computer's thread rows, with icons, plus the tab's own rows", async () => {
    await openMenu();
    const rows = page.getByRole("menuitem").elements();
    expect(rows.map((row) => row.textContent)).toEqual([
      "Rename thread",
      "Pin thread",
      "Mark unread",
      "Snooze",
      "Copy",
      "Open Path in Terminal",
      "Close tab",
      "Archive",
      "Delete",
    ]);
    for (const row of rows.slice(0, 6)) {
      expect(row.querySelector('[data-slot="central-icon"], svg')).not.toBeNull();
    }
  });

  it("runs the tab's row and nothing else", async () => {
    await openMenu();
    await page.getByRole("menuitem", { name: "Close tab" }).click();
    await vi.waitFor(() => expect(onExtraAction).toHaveBeenCalledWith("close-tab"));
    expect(fixture.dispatch).not.toHaveBeenCalled();
  });

  it("archives on the host and lets the tab close itself", async () => {
    fixture.dispatch.mockResolvedValue({ sequence: 1 });
    await openMenu();
    await page.getByRole("menuitem", { name: "Archive" }).click();
    await vi.waitFor(() => expect(onRemoved).toHaveBeenCalledOnce());
    expect(fixture.dispatch).toHaveBeenCalledWith(
      expect.objectContaining({ type: "thread.archive", threadId: THREAD }),
    );
    expect(fixture.navigate).not.toHaveBeenCalled();
  });
});
