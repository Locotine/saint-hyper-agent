// FILE: hostBrowserRelay.test.ts
// Purpose: A host's browser calls run in this computer's browser, for the host's own threads and
//          with the host's local servers forwarded.
// Layer: Web host connections test

import { ThreadId, type BrowserRelayEvent, type BrowserRelayRequest } from "@saint/contracts";
import { describe, expect, it, vi } from "vitest";

import { serveHostBrowser } from "./hostBrowserRelay";

const THREAD = ThreadId.makeUnsafe("thread-on-host");
const LOCAL_THREAD = ThreadId.makeUnsafe("thread-here");

const request = (over: Partial<BrowserRelayRequest> = {}): BrowserRelayRequest => ({
  type: "request",
  requestId: "r1",
  threadId: THREAD,
  tool: "browser_open",
  arguments: {},
  ...over,
});

function setup(over: { forwardUrl?: (url: string) => Promise<string>; hangs?: boolean } = {}) {
  let listener: ((event: BrowserRelayEvent) => void) | undefined;
  const runHostTool = vi.fn((_input: Omit<BrowserRelayRequest, "type">) =>
    over.hangs ? new Promise<never>(() => undefined) : Promise.resolve({ result: { tabId: "t" } }),
  );
  const cancelHostTool = vi.fn(async (_requestId: string) => undefined);
  const answer = vi.fn(async (_input: unknown) => undefined);
  const forwardUrl = vi.fn(
    over.forwardUrl ?? (async (url: string) => url.replace(/\/\/[^/]+/, "//127.0.0.1:49152")),
  );
  const stop = serveHostBrowser({
    browser: { runHostTool, cancelHostTool },
    subscribe: (next) => {
      listener = next;
      return () => {
        listener = undefined;
      };
    },
    answer,
    isForeignThread: (threadId) => threadId === LOCAL_THREAD,
    forwardUrl,
  });
  return {
    runHostTool,
    cancelHostTool,
    answer,
    forwardUrl,
    stop,
    emit: (event: BrowserRelayEvent) => listener?.(event),
    listening: () => listener !== undefined,
  };
}

describe("serveHostBrowser", () => {
  it("runs a call and answers the host with its result", async () => {
    const relay = setup();
    const files = [{ name: "a.txt", data: "aGk=" }];
    relay.emit(request({ arguments: { url: "https://example.com" }, files }));
    await vi.waitFor(() =>
      expect(relay.answer).toHaveBeenCalledWith({ requestId: "r1", result: { tabId: "t" } }),
    );
    expect(relay.runHostTool).toHaveBeenCalledWith({
      requestId: "r1",
      threadId: THREAD,
      tool: "browser_open",
      arguments: { url: "https://example.com" },
      files,
    });
    expect(relay.forwardUrl).not.toHaveBeenCalled();
  });

  it.each(["http://localhost:5173/a", "localhost:5173/a", "127.0.0.1:5173/a", "0.0.0.0:5173/a"])(
    "opens %s on the host, not on this computer",
    async (url) => {
      const relay = setup();
      relay.emit(request({ arguments: { url } }));
      await vi.waitFor(() => expect(relay.answer).toHaveBeenCalled());
      expect(relay.runHostTool.mock.calls[0]?.[0].arguments).toEqual({
        url: "http://127.0.0.1:49152/a",
      });
    },
  );

  it("never opens this computer's port when the host's cannot be forwarded", async () => {
    const relay = setup({ forwardUrl: () => Promise.reject(new Error("no tunnel")) });
    relay.emit(request({ arguments: { url: "localhost:5173" } }));
    await vi.waitFor(() => expect(relay.answer).toHaveBeenCalled());
    expect(relay.runHostTool).not.toHaveBeenCalled();
    expect(relay.answer.mock.calls[0]?.[0]).toMatchObject({
      error: { code: "BrowserNavigationBlocked", message: expect.stringContaining("no tunnel") },
    });
  });

  it("keeps a host out of the tabs of this computer's chats", async () => {
    const relay = setup();
    relay.emit(request({ threadId: LOCAL_THREAD, tool: "browser_tabs" }));
    await vi.waitFor(() => expect(relay.answer).toHaveBeenCalled());
    expect(relay.runHostTool).not.toHaveBeenCalled();
    expect(relay.answer.mock.calls[0]?.[0]).toMatchObject({
      error: { code: "BrowserTabScopeViolation" },
    });
  });

  it("stops a cancelled call, and every call when the host goes away", async () => {
    const relay = setup({ hangs: true });
    relay.emit(request());
    relay.emit(request({ requestId: "r2" }));
    await vi.waitFor(() => expect(relay.runHostTool).toHaveBeenCalledTimes(2));
    relay.emit({ type: "cancel", requestId: "r1" });
    expect(relay.cancelHostTool.mock.calls).toEqual([["r1"]]);
    relay.stop();
    expect(relay.cancelHostTool.mock.calls).toEqual([["r1"], ["r2"]]);
    expect(relay.listening()).toBe(false);
    expect(relay.answer).not.toHaveBeenCalled();
  });

  it("does not run a call that was cancelled while its port was forwarded", async () => {
    let forwarded: (url: string) => void = () => undefined;
    const relay = setup({ forwardUrl: () => new Promise((resolve) => (forwarded = resolve)) });
    relay.emit(request({ arguments: { url: "localhost:1" } }));
    relay.emit({ type: "cancel", requestId: "r1" });
    forwarded("http://127.0.0.1:2");
    await Promise.resolve();
    await Promise.resolve();
    expect(relay.runHostTool).not.toHaveBeenCalled();
  });

  it("offers nothing without the desktop app", () => {
    const subscribe = vi.fn(() => () => undefined);
    serveHostBrowser({
      browser: undefined,
      subscribe,
      answer: async () => undefined,
      isForeignThread: () => false,
      forwardUrl: async (url) => url,
    });
    expect(subscribe).not.toHaveBeenCalled();
  });
});
