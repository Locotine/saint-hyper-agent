// Actions that appear on hover must be visible on a touch screen, which has none.
import "../index.css";

import { ThreadId, TurnId } from "@saint/contracts";
import { cdp, page } from "vitest/browser";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

import type { WorkLogEntry } from "~/session-logic";
import { makeThread } from "~/storeTestFixtures";

import { EditedFileRow } from "./chat/EditedFileRow";
import { SubagentRunCard } from "./chat/SubagentRunCard";
import { SubagentRunContext, type SubagentRunContextValue } from "./chat/subagentRunContext";
import { SidebarArchivedHubs } from "./SidebarHubRow";
import { SidebarProvider } from "./ui/sidebar";

const emulateTouch = (enabled: boolean) =>
  (cdp() as unknown as { send: (method: string, params: object) => Promise<unknown> }).send(
    "Emulation.setTouchEmulationEnabled",
    { enabled, maxTouchPoints: enabled ? 5 : 1 },
  );
const shown = (element: Element) => {
  for (let node: Element | null = element; node; node = node.parentElement) {
    const style = getComputedStyle(node);
    if (style.opacity === "0" || style.pointerEvents === "none") return false;
  }
  return true;
};

beforeEach(async () => {
  await emulateTouch(true);
  await page.viewport(390, 844);
  expect(matchMedia("(pointer: coarse)").matches).toBe(true);
});
afterEach(async () => {
  await emulateTouch(false);
  await page.viewport(1280, 900);
});

it("shows an edited file's actions beside its counts", async () => {
  await render(
    <EditedFileRow
      filePath="src/a/long/folder/name/that/fills/the/row/file.ts"
      fileKind="modified"
      additions={12}
      deletions={3}
      workspaceRoot="/workspace"
      keybindings={[]}
      availableEditors={["vscode"]}
      fontSize={13}
      onReview={() => {}}
    />,
  );
  const options = page.getByRole("button", { name: /^Open .* options$/ }).element();
  await vi.waitFor(() => expect(shown(options)).toBe(true));
  const counts = document.querySelector("[data-edited-file-stat]")!.getBoundingClientRect();
  const group = options.parentElement!.getBoundingClientRect();
  expect(group.left).toBeGreaterThanOrEqual(counts.right);
  expect(group.right).toBeLessThanOrEqual(390);
});

it("shows Unarchive on an archived hub without covering its name", async () => {
  const onUnarchive = vi.fn();
  await render(
    <SidebarProvider>
      <div style={{ width: 300 }}>
        <SidebarArchivedHubs
          hubs={[{ id: "h", label: "A hub with quite a long name here", coordinatorIcon: null }]}
          onContextMenu={() => {}}
          onUnarchive={onUnarchive}
        />
      </div>
    </SidebarProvider>,
  );
  await page.getByRole("button", { name: "Archived hubs" }).click();
  const button = page.getByRole("button", { name: /^Unarchive/ });
  await vi.waitFor(() => expect(shown(button.element())).toBe(true));
  const name = page.getByText("A hub with quite a long name here").element();
  expect(name.getBoundingClientRect().right).toBeLessThanOrEqual(
    button.element().getBoundingClientRect().left,
  );
  await button.click();
  expect(onUnarchive).toHaveBeenCalledWith("h");
});

it("offers Run in background for a running subagent on a phone", async () => {
  const parent = ThreadId.makeUnsafe("parent");
  const child = ThreadId.makeUnsafe("subagent:parent:outer");
  const launchedAt = new Date().toISOString();
  const entry: WorkLogEntry = {
    id: "subagent-run:launch",
    createdAt: launchedAt,
    turnId: TurnId.makeUnsafe("turn"),
    label: "Subagents",
    tone: "info",
    subagents: [
      { threadId: "outer", resolvedThreadId: child, nickname: "Survey", rawStatus: "running" },
    ],
    subagentRun: {
      members: [
        {
          key: "outer",
          launchedAt,
          latestStep: null,
          outcome: null,
          failure: null,
          settledAt: null,
        },
      ],
    },
  };
  const onBackground = vi.fn();
  const value: SubagentRunContextValue = {
    parentThreadId: parent,
    liveTurnId: entry.turnId ?? null,
    threads: [
      makeThread({
        id: child,
        parentThreadId: parent,
        sourceThreadId: parent,
        createdAt: launchedAt,
      }),
    ],
    backgroundedProviderThreadIds: new Set(),
    taskEndByToolUseId: new Map(),
    visibility: null,
    onOpenThread: vi.fn(),
    onStop: vi.fn(),
    onBackground,
  };
  await render(
    <div style={{ width: 360 }}>
      <SubagentRunContext.Provider value={value}>
        <SubagentRunCard workEntry={entry} />
      </SubagentRunContext.Provider>
    </div>,
  );
  document.querySelector<HTMLElement>('[data-testid="subagent-run-card"] button')!.click();
  const button = page.getByRole("button", { name: /^Run in background/ });
  await expect.element(button).toBeVisible();
  await vi.waitFor(() => expect(shown(button.element())).toBe(true));
  await button.click();
  expect(onBackground).toHaveBeenCalledOnce();
});
