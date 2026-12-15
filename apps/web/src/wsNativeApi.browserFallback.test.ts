// FILE: wsNativeApi.browserFallback.test.ts
// Purpose: Verifies the PWA/web fallback browser API works in non-secure HTTP LAN contexts
//          where `crypto.randomUUID` and `window.desktopBridge` are absent.

import type { ThreadId } from "@saint/contracts";
import { afterEach, describe, expect, it, vi } from "vitest";

import { createHostNativeApi } from "./wsNativeApi";
import type { WsTransport } from "./wsTransport";

const TEST_THREAD_ID = "thread-pwa-browser-test" as ThreadId;

function makeStubTransport(): WsTransport {
  const base: Record<string, unknown> = {
    request: vi.fn(),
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

describe("wsNativeApi browser fallback on PWA / non-secure HTTP LAN", () => {
  const originalRandomUUID = globalThis.crypto.randomUUID;
  const originalWindow = globalThis.window;

  afterEach(() => {
    Object.defineProperty(globalThis.crypto, "randomUUID", {
      value: originalRandomUUID,
      configurable: true,
      writable: true,
    });
    if (originalWindow === undefined) {
      // @ts-expect-error restoring undefined window in node test env
      delete globalThis.window;
    } else {
      globalThis.window = originalWindow;
    }
  });

  it("opens, navigates to google.com, tracks back/forward history, and opens new tabs without crypto.randomUUID", async () => {
    Object.defineProperty(globalThis.crypto, "randomUUID", {
      value: undefined,
      configurable: true,
      writable: true,
    });
    globalThis.window = {} as Window & typeof globalThis;

    const api = createHostNativeApi(makeStubTransport());

    const opened = await api.browser.open({ threadId: TEST_THREAD_ID });
    expect(opened.open).toBe(true);
    expect(opened.tabs).toHaveLength(1);
    const firstTabId = opened.tabs[0]!.id;
    expect(firstTabId).toMatch(/^[0-9a-f-]{36}$/i);

    const atGoogle = await api.browser.navigate({
      threadId: TEST_THREAD_ID,
      tabId: firstTabId,
      url: "https://google.com",
    });
    expect(atGoogle.tabs[0]?.url).toBe("https://google.com");
    expect(atGoogle.tabs[0]?.lastCommittedUrl).toBe("https://google.com");
    expect(atGoogle.tabs[0]?.canGoBack).toBe(false);

    const atExample = await api.browser.navigate({
      threadId: TEST_THREAD_ID,
      tabId: firstTabId,
      url: "https://example.com",
    });
    expect(atExample.tabs[0]?.url).toBe("https://example.com");
    expect(atExample.tabs[0]?.canGoBack).toBe(true);
    expect(atExample.tabs[0]?.canGoForward).toBe(false);

    const back = await api.browser.goBack({ threadId: TEST_THREAD_ID, tabId: firstTabId });
    expect(back.tabs[0]?.url).toBe("https://google.com");
    expect(back.tabs[0]?.canGoForward).toBe(true);

    const forward = await api.browser.goForward({ threadId: TEST_THREAD_ID, tabId: firstTabId });
    expect(forward.tabs[0]?.url).toBe("https://example.com");

    const withSecondTab = await api.browser.newTab({
      threadId: TEST_THREAD_ID,
      url: "https://github.com",
      activate: true,
    });
    expect(withSecondTab.tabs).toHaveLength(2);
    expect(withSecondTab.activeTabId).toBe(withSecondTab.tabs[1]?.id);

    await api.browser.close({ threadId: TEST_THREAD_ID });
  });
});
