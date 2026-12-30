import "../index.css";

import { page } from "vitest/browser";
import { afterEach, describe, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

import {
  ProjectContextMenu,
  type LocalProjectMenuRows,
  type ProjectMenuDevServer,
} from "./ProjectContextMenu";

const LOCAL_ROWS: LocalProjectMenuRows = {
  moveToSpace: <div role="menuitem">Move to space</div>,
  coordinator: null,
  hasArchivableThreads: true,
};

const screens: Awaited<ReturnType<typeof render>>[] = [];

async function mountMenu(
  local?: LocalProjectMenuRows,
  devServer: ProjectMenuDevServer = { isRunning: false, hasOpenServer: false },
) {
  const onAction = vi.fn();
  screens.push(
    await render(
      <ProjectContextMenu
        position={{ x: 40, y: 40 }}
        onClose={() => undefined}
        onAction={onAction}
        pinLabel="Pin project"
        hasThreads
        devServer={devServer}
        {...(local ? { local } : {})}
      />,
    ),
  );
  return onAction;
}

afterEach(async () => {
  for (const screen of screens.splice(0)) await screen.unmount();
});

describe("ProjectContextMenu", () => {
  it("gives a remote host's project the rows that work on the host, ending in Remove", async () => {
    const onAction = await mountMenu();
    const items = page.getByRole("menuitem");
    await expect.element(items.first()).toBeVisible();
    const labels = Array.from(document.querySelectorAll('[role="menuitem"]')).map((item) =>
      item.textContent?.trim(),
    );
    expect(labels).toEqual([
      "Copy Path",
      "Start dev",
      "Edit project",
      "Change project path…",
      "Pin project",
      "Archive threads",
      "Delete threads",
      "Remove",
    ]);
    await page.getByRole("menuitem", { name: "Remove" }).click();
    expect(onAction).toHaveBeenCalledWith("delete");
  });

  it("stops and opens a remote host's running dev server", async () => {
    const onAction = await mountMenu(undefined, { isRunning: true, hasOpenServer: true });
    await expect.element(page.getByRole("menuitem", { name: "Stop dev" })).toBeVisible();
    expect(page.getByRole("menuitem", { name: "Start dev" }).query()).toBeNull();
    await page.getByRole("menuitem", { name: "Open dev server" }).click();
    expect(onAction).toHaveBeenCalledWith("open-dev-server");
  });

  it("keeps Finder, Kanban and spaces for this computer's projects", async () => {
    await mountMenu(LOCAL_ROWS);
    await expect.element(page.getByRole("menuitem", { name: "Open in Finder" })).toBeVisible();
    const labels = Array.from(document.querySelectorAll('[role="menuitem"]')).map((item) =>
      item.textContent?.trim(),
    );
    expect(labels).toEqual([
      "Open in Finder",
      "Open in Kanban",
      "Copy Path",
      "Start dev",
      "Move to space",
      "Edit project",
      "Change project path…",
      "Pin project",
      "Archive threads",
      "Delete threads",
      "Remove",
    ]);
  });
});
