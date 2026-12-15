// FILE: PwaBrowserAndZoom.browser.tsx
// Purpose: Real Chromium E2E covering (1) PWA native-app pinch-zoom lock and viewport rules,
//          and (2) full BrowserPanel navigation (google.com, new tab, copy link) under non-secure
//          HTTP LAN conditions (no desktopBridge, no crypto.randomUUID).

import type { ThreadId } from "@saint/contracts";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

import { installPwaSafeAreaSync } from "~/lib/pwaSafeArea";
import { readPwaZoomScale, resetPwaZoomScale } from "~/lib/pwaZoom";
import { createHostNativeApi } from "~/wsNativeApi";
import type { WsTransport } from "~/wsTransport";

vi.mock("~/hosts/hostApi", () => ({
  apiFor: vi.fn(),
}));
vi.mock("~/nativeApi", () => ({
  readLocalNativeApi: vi.fn(),
  ensureLocalNativeApi: vi.fn(),
  onNativeApiServerCapabilitiesChange: vi.fn(() => () => {}),
  readNativeApiServerCapability: vi.fn(() => false),
}));

import { apiFor } from "~/hosts/hostApi";
import { ensureLocalNativeApi, readLocalNativeApi } from "~/nativeApi";
import BrowserPanel from "./BrowserPanel";

const TEST_THREAD_ID = "thread-pwa-e2e-1" as ThreadId;

function makeStubTransport(): WsTransport {
  const base: Record<string, unknown> = {
    request: vi.fn(async () => ({ servers: [] })),
    subscribe: vi.fn(() => () => {}),
    getLatestPush: vi.fn(() => null),
    dispose: vi.fn(),
  };
  return new Proxy(base, {
    get(target, prop) {
      if (prop in target) return target[prop as string];
      return vi.fn(() => () => {});
    },
  }) as unknown as WsTransport;
}

const originalRandomUUID = globalThis.crypto.randomUUID;
const originalMatchMedia = window.matchMedia;

afterEach(() => {
  Object.defineProperty(globalThis.crypto, "randomUUID", {
    value: originalRandomUUID,
    configurable: true,
    writable: true,
  });
  window.matchMedia = originalMatchMedia;
  resetPwaZoomScale();
  document.body.innerHTML = "";
  vi.clearAllMocks();
});

it("translates PWA pinch gestures into Termius-style responsive UI zoom while preserving full-width layout and opt-in containers", async () => {
  window.matchMedia = ((query: string) =>
    ({
      matches: query.includes("standalone") || query.includes("coarse"),
      media: query,
      onchange: null,
      addListener: () => {},
      removeListener: () => {},
      addEventListener: () => {},
      removeEventListener: () => {},
      dispatchEvent: () => false,
    }) as MediaQueryList) as typeof window.matchMedia;

  const dispose = installPwaSafeAreaSync();
  try {
    const shellNode = document.createElement("div");
    shellNode.style.width = "100%";
    shellNode.textContent =
      "Long responsive transcript content that must reflow cleanly inside the viewport on zoom in and zoom out without horizontal overflow.";
    const zoomableNode = document.createElement("div");
    zoomableNode.setAttribute("data-allow-pinch-zoom", "true");
    document.body.append(shellNode, zoomableNode);

    // 1) Pinch zoom in via Safari gesture events -> scales UI up responsively
    const startIn = new Event("gesturestart", { bubbles: true, cancelable: true });
    shellNode.dispatchEvent(startIn);
    expect(startIn.defaultPrevented).toBe(true);

    const changeIn = new Event("gesturechange", { bubbles: true, cancelable: true });
    Object.defineProperty(changeIn, "scale", { value: 1.4 });
    shellNode.dispatchEvent(changeIn);
    expect(changeIn.defaultPrevented).toBe(true);

    const endIn = new Event("gestureend", { bubbles: true, cancelable: true });
    shellNode.dispatchEvent(endIn);
    expect(readPwaZoomScale()).toBe(1.4);
    expect(document.documentElement.style.getPropertyValue("--pwa-zoom-scale")).toBe("1.4");
    expect(document.documentElement.scrollWidth).toBe(window.innerWidth);

    // 2) Pinch zoom out -> scales UI down while keeping full viewport width
    const startOut = new Event("gesturestart", { bubbles: true, cancelable: true });
    shellNode.dispatchEvent(startOut);
    const changeOut = new Event("gesturechange", { bubbles: true, cancelable: true });
    Object.defineProperty(changeOut, "scale", { value: 0.55 });
    shellNode.dispatchEvent(changeOut);
    const endOut = new Event("gestureend", { bubbles: true, cancelable: true });
    shellNode.dispatchEvent(endOut);
    expect(readPwaZoomScale()).toBe(0.77);
    expect(document.documentElement.style.getPropertyValue("--pwa-zoom-scale")).toBe("0.77");
    expect(document.documentElement.scrollWidth).toBe(window.innerWidth);

    // 3) Opt-in pinch container still receives native pinch untouched
    const optInGesture = new Event("gesturestart", { bubbles: true, cancelable: true });
    zoomableNode.dispatchEvent(optInGesture);
    expect(optInGesture.defaultPrevented).toBe(false);
  } finally {
    dispose();
  }
});

it("opens BrowserPanel on PWA without crypto.randomUUID, navigates to google.com, copies link, and opens new tabs cleanly", async () => {
  Object.defineProperty(globalThis.crypto, "randomUUID", {
    value: undefined,
    configurable: true,
    writable: true,
  });

  const api = createHostNativeApi(makeStubTransport());
  vi.mocked(apiFor).mockReturnValue(api);
  vi.mocked(readLocalNativeApi).mockReturnValue(api);
  vi.mocked(ensureLocalNativeApi).mockReturnValue(api);

  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });

  await render(
    <QueryClientProvider client={queryClient}>
      <div style={{ width: "390px", height: "844px", display: "flex" }}>
        <BrowserPanel
          threadId={TEST_THREAD_ID}
          mode="sheet"
          runtimeMode="live"
          onClosePanel={() => {}}
        />
      </div>
    </QueryClientProvider>,
  );

  // 1) Panel opens cleanly with zero error banner.
  const addressInput = await vi.waitFor(() => {
    const input = document.querySelector<HTMLInputElement>(
      'input[placeholder="Search or enter a URL"]',
    );
    expect(input).not.toBeNull();
    expect(document.body.textContent).not.toContain("Couldn't complete that browser action");
    return input!;
  });

  // iOS-friendly URL input attributes
  expect(addressInput.getAttribute("inputmode")).toBe("url");
  expect(addressInput.getAttribute("enterkeyhint")).toBe("go");
  expect(addressInput.getAttribute("autocapitalize")).toBe("none");

  // Copy screenshot button must be disabled on PWA so tapping it cannot trigger an error.
  const screenshotButton = document.querySelector<HTMLButtonElement>(
    'button[aria-label="Copy screenshot"]',
  );
  expect(screenshotButton?.disabled).toBe(true);

  // 2) Enter google.com and submit -> navigates cleanly and renders Open in new tab card.
  const nativeSetter = Object.getOwnPropertyDescriptor(
    window.HTMLInputElement.prototype,
    "value",
  )?.set;
  nativeSetter?.call(addressInput, "google.com");
  addressInput.dispatchEvent(new Event("input", { bubbles: true }));
  addressInput.form?.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));

  await vi.waitFor(() => {
    const iframe = document.querySelector<HTMLIFrameElement>("iframe");
    expect(iframe).not.toBeNull();
    expect(iframe?.getAttribute("src")).toContain("https://google.com");
    expect(document.body.textContent).toContain("https://google.com");
    expect(document.body.textContent).toContain("Open in new tab");
    expect(document.body.textContent).not.toContain("Couldn't complete that browser action");
  });

  // 3) Copy link button works without throwing an error banner.
  const copyLinkButton = document.querySelector<HTMLButtonElement>(
    'button[aria-label="Copy link"]',
  );
  expect(copyLinkButton).not.toBeNull();
  copyLinkButton?.click();
  await vi.waitFor(() => {
    expect(document.body.textContent).not.toContain("Couldn't complete that browser action");
  });

  // 4) Creating a new tab succeeds without crypto.randomUUID.
  const newTabButton = document.querySelector<HTMLButtonElement>('button[aria-label="New tab"]');
  expect(newTabButton).not.toBeNull();
  newTabButton?.click();
  await vi.waitFor(() => {
    expect(document.body.textContent).not.toContain("Couldn't complete that browser action");
  });
});
