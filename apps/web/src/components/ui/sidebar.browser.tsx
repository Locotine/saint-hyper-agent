import "../../index.css";

import { useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { cdp, page } from "vitest/browser";
import { render } from "vitest-browser-react";

import {
  Sidebar,
  SidebarInset,
  SidebarProvider,
  SidebarTrigger,
  SIDEBAR_OFFCANVAS_MOTION_CLASS,
  useSidebar,
} from "./sidebar";

function Controls({ name }: { name: string }) {
  const { state } = useSidebar();
  return (
    <>
      <SidebarTrigger aria-label={`Toggle ${name}`} />
      <output aria-label={`${name} state`}>{state}</output>
    </>
  );
}

function ControlledSidebar() {
  const [open, setOpen] = useState(true);
  return (
    <SidebarProvider open={open} onOpenChange={setOpen}>
      <Controls name="right" />
    </SidebarProvider>
  );
}

afterEach(() => vi.unstubAllGlobals());

describe("sidebar toggles", () => {
  it.each(["left", "right"] as const)(
    "settles the %s panel and layout gap immediately with reduced motion",
    async (side) => {
      const protocol = cdp() as {
        send(
          method: "Emulation.setEmulatedMedia",
          params: { features: { name: string; value: string }[] },
        ): Promise<void>;
      };
      await protocol.send("Emulation.setEmulatedMedia", {
        features: [{ name: "prefers-reduced-motion", value: "reduce" }],
      });
      await page.viewport(1280, 800);
      const screen = await render(
        <SidebarProvider defaultOpen>
          <SidebarTrigger aria-label="Toggle motion panel" className="relative z-50" />
          <Sidebar
            side={side}
            className={SIDEBAR_OFFCANVAS_MOTION_CLASS}
            gapClassName={SIDEBAR_OFFCANVAS_MOTION_CLASS}
          >
            Panel content
          </Sidebar>
        </SidebarProvider>,
      );
      try {
        const panel = screen.container.querySelector<HTMLElement>(
          '[data-slot="sidebar-container"]',
        )!;
        const gap = screen.container.querySelector<HTMLElement>('[data-slot="sidebar-gap"]')!;
        const initial = panel.getBoundingClientRect();
        await page.getByRole("button", { name: "Toggle motion panel" }).click();
        expect(panel.getAnimations()).toHaveLength(0);
        expect(gap.getAnimations()).toHaveLength(0);
        expect(panel.getBoundingClientRect().left).toBeCloseTo(
          initial.left + (side === "left" ? -initial.width : initial.width),
          0,
        );
        expect(gap.getBoundingClientRect().width).toBe(0);
        await page.getByRole("button", { name: "Toggle motion panel" }).click();
        expect(panel.getAnimations()).toHaveLength(0);
        expect(gap.getAnimations()).toHaveLength(0);
        expect(panel.getBoundingClientRect().left).toBeCloseTo(initial.left, 0);
        expect(gap.getBoundingClientRect().width).toBeCloseTo(initial.width, 0);
      } finally {
        await screen.unmount();
        await protocol.send("Emulation.setEmulatedMedia", {
          features: [{ name: "prefers-reduced-motion", value: "no-preference" }],
        });
      }
    },
  );

  it.each(["missing", "rejecting"])(
    "toggles controlled and uncontrolled sidebars when CookieStore is %s",
    async (cookieStoreState) => {
      await page.viewport(1280, 800);
      vi.stubGlobal(
        "cookieStore",
        cookieStoreState === "missing"
          ? undefined
          : {
              set: () =>
                Promise.reject(
                  new TypeError("An unknown error occurred while writing the cookie."),
                ),
            },
      );
      const screen = await render(
        <>
          <SidebarProvider defaultOpen>
            <Controls name="left" />
          </SidebarProvider>
          <ControlledSidebar />
        </>,
      );
      try {
        for (const state of ["collapsed", "expanded"]) {
          for (const name of ["left", "right"]) {
            await page.getByRole("button", { name: `Toggle ${name}` }).click();
            await expect
              .element(page.getByRole("status", { name: `${name} state` }))
              .toHaveTextContent(state);
          }
        }
      } finally {
        await screen.unmount();
      }
    },
  );

  it("applies PWA safe-area top and bottom insets without clipping or double-padding on mobile portrait and landscape", async () => {
    const root = document.documentElement;
    await page.viewport(393, 852);
    root.style.setProperty("--app-safe-area-top-fallback", "59px");
    root.style.setProperty("--app-safe-area-bottom-fallback", "34px");

    const screen = await render(
      <SidebarProvider
        defaultOpen
        data-sidebar-layout="rail"
        className="h-[var(--app-viewport-height)] min-h-0 overflow-hidden app-shell-safe-area"
        style={{ "--app-top-strip-height": "44px" } as React.CSSProperties}
      >
        <Sidebar side="left" collapsible="offcanvas">
          <div data-testid="mobile-sidebar-top">Mobile sidebar item</div>
        </Sidebar>
        <div className="relative flex h-full min-h-0 min-w-0 flex-1">
          <div
            data-testid="route-card"
            className="chat-content-card relative flex h-dvh min-h-0 min-w-0 flex-1 overflow-hidden"
          >
            <SidebarInset className="h-dvh min-h-0 overflow-hidden">
              <header data-testid="mobile-header" className="flex h-[44px] items-center px-3">
                <SidebarTrigger aria-label="Open mobile drawer" />
              </header>
              <div className="flex-1" />
              <footer data-testid="mobile-composer" className="h-12">
                Composer
              </footer>
            </SidebarInset>
          </div>
        </div>
      </SidebarProvider>,
    );

    try {
      const headerRect = screen.container
        .querySelector<HTMLElement>('[data-testid="mobile-header"]')!
        .getBoundingClientRect();
      const cardRect = screen.container
        .querySelector<HTMLElement>('[data-testid="route-card"]')!
        .getBoundingClientRect();
      const composerRect = screen.container
        .querySelector<HTMLElement>('[data-testid="mobile-composer"]')!
        .getBoundingClientRect();

      expect(headerRect.top).toBeCloseTo(59, 0);
      expect(cardRect.bottom).toBeLessThanOrEqual(852 - 34);
      expect(composerRect.bottom).toBeLessThanOrEqual(852 - 34);

      await page.getByRole("button", { name: "Open mobile drawer" }).click();
      await expect.element(page.getByTestId("mobile-sidebar-top")).toBeVisible();

      const mobileSidebarTopRect = document
        .querySelector<HTMLElement>('[data-testid="mobile-sidebar-top"]')!
        .getBoundingClientRect();
      // Exactly 59px from top (cleared once, never double-padded to 118px).
      expect(mobileSidebarTopRect.top).toBeCloseTo(59, 0);

      // Rotate to landscape (iPhone 15 Pro landscape: left=59, right=59, top=0, bottom=21).
      await page.viewport(852, 393);
      root.style.setProperty("--app-safe-area-top-fallback", "0px");
      root.style.setProperty("--app-safe-area-right-fallback", "59px");
      root.style.setProperty("--app-safe-area-bottom-fallback", "21px");
      root.style.setProperty("--app-safe-area-left-fallback", "59px");

      const landscapeCardRect = screen.container
        .querySelector<HTMLElement>('[data-testid="route-card"]')!
        .getBoundingClientRect();
      const landscapeComposerRect = screen.container
        .querySelector<HTMLElement>('[data-testid="mobile-composer"]')!
        .getBoundingClientRect();

      expect(landscapeCardRect.left).toBeGreaterThanOrEqual(59);
      expect(landscapeCardRect.right).toBeLessThanOrEqual(852 - 59);
      expect(landscapeComposerRect.bottom).toBeLessThanOrEqual(393 - 21);
    } finally {
      await screen.unmount();
      root.style.removeProperty("--app-safe-area-top-fallback");
      root.style.removeProperty("--app-safe-area-right-fallback");
      root.style.removeProperty("--app-safe-area-bottom-fallback");
      root.style.removeProperty("--app-safe-area-left-fallback");
    }
  });
});
