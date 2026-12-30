import "../../index.css";

import { page } from "vitest/browser";
import { afterEach, describe, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

import { ComposerCommandMenu, type ComposerCommandItem } from "./ComposerCommandMenu";
import { ComposerMenuPanel } from "./ComposerMenuPanel";

async function mountMenu(input: {
  isLoading: boolean;
  triggerKind: "mention" | "skill" | "slash-command" | null;
  emptyStateText?: string;
  items?: ComposerCommandItem[];
}) {
  const host = document.createElement("div");
  document.body.append(host);
  const screen = await render(
    <ComposerCommandMenu
      items={input.items ?? []}
      resolvedTheme="dark"
      isLoading={input.isLoading}
      triggerKind={input.triggerKind}
      {...(input.emptyStateText === undefined ? {} : { emptyStateText: input.emptyStateText })}
      activeItemId={null}
      onHighlightedItemChange={vi.fn()}
      onSelect={vi.fn()}
    />,
    { container: host },
  );

  return {
    cleanup: async () => {
      await screen.unmount();
      host.remove();
    },
  };
}

describe("ComposerCommandMenu empty states", () => {
  afterEach(() => {
    document.body.innerHTML = "";
  });

  it.each([
    ["mention", "mention", "Searching mentions..."],
    ["slash command", "slash-command", "Loading commands..."],
  ] as const)(
    "shows the %s loading label before results are available",
    async (_label, triggerKind, text) => {
      const menu = await mountMenu({ isLoading: true, triggerKind });

      try {
        await expect.element(page.getByText(text, { exact: true })).toBeVisible();
        if (triggerKind === "mention") {
          await expect.element(page.getByText("Files", { exact: true })).toBeVisible();
        } else {
          expect(document.querySelector('[data-slot="command-list"]')).toBeNull();
        }
      } finally {
        await menu.cleanup();
      }
    },
  );

  it("uses the supplied empty copy after loading completes", async () => {
    const menu = await mountMenu({
      isLoading: false,
      triggerKind: "slash-command",
      emptyStateText: "No commands are available for this provider.",
    });

    try {
      await expect
        .element(page.getByText("No commands are available for this provider.", { exact: true }))
        .toBeVisible();
      expect(document.body.textContent).not.toContain("Loading commands...");
    } finally {
      await menu.cleanup();
    }
  });
});

describe("ComposerMenuPanel with hundreds of rows", () => {
  it("mounts the rows near what is shown, and the rest on scroll or by keyboard", async () => {
    const groups = [0, 1].map((group) => ({
      id: `group-${group}`,
      label: `Group ${group}`,
      rows: Array.from({ length: 150 }, (_, row) => ({
        id: `row-${group * 150 + row}`,
        title: `Row ${group * 150 + row}`,
      })),
    }));
    const panel = (activeRowId: string | null) => (
      <ComposerMenuPanel
        groups={groups}
        activeRowId={activeRowId}
        onHighlightRow={vi.fn()}
        onSelectRow={vi.fn()}
      />
    );
    const mounted = () => document.querySelectorAll('[data-slot="command-item"]').length;
    const screen = await render(panel("row-0"));
    try {
      expect(mounted()).toBe(24);

      const scroller = document.querySelector<HTMLElement>('[data-slot="scroll-area-viewport"]')!;
      for (let step = 0; step < 20 && mounted() < 300; step += 1) {
        const before = mounted();
        scroller.scrollTop = scroller.scrollHeight;
        await vi.waitFor(() => expect(mounted()).toBeGreaterThan(before));
      }
      expect(mounted()).toBe(300);
    } finally {
      await screen.unmount();
    }

    // Arrow up from the first row goes to the last one.
    const second = await render(panel("row-0"));
    try {
      expect(mounted()).toBe(24);
      await second.rerender(panel("row-299"));
      await expect.element(page.getByText("Row 299", { exact: true })).toBeInViewport();
    } finally {
      await second.unmount();
    }
  });
});

describe("ComposerCommandMenu provider command notices", () => {
  afterEach(() => {
    document.body.innerHTML = "";
  });

  it("explains an unavailable provider command from a warning tooltip", async () => {
    const notice = "/design needs Claude Artifacts, which are off in Saint sessions by default.";
    const summary = "Artifacts are off. Turn them on in Settings.";
    const menu = await mountMenu({
      isLoading: false,
      triggerKind: "slash-command",
      items: [
        {
          id: "provider-command:claudeAgent:design",
          type: "provider-native-command",
          provider: "claudeAgent",
          command: "design",
          label: "/design",
          description: "Make a new Design artifact from a brief",
          notice: { summary, detail: notice },
        },
        {
          id: "provider-command:claudeAgent:compact",
          type: "provider-native-command",
          provider: "claudeAgent",
          command: "compact",
          label: "/compact",
          description: "Compact context",
        },
      ],
    });

    try {
      // Readable from the row alone, since keyboard use never focuses the icon.
      await expect.element(page.getByText(summary, { exact: true })).toBeVisible();
      const badge = page.getByRole("img", { name: notice });
      await expect.element(badge).toBeVisible();
      expect(document.querySelectorAll('[role="img"][aria-label]').length).toBe(1);
      await badge.hover();
      await expect.element(page.getByText(notice, { exact: true })).toBeVisible();
    } finally {
      await menu.cleanup();
    }
  });
});
