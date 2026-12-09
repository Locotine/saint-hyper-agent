import { describe, expect, it, vi } from "vitest";
import {
  createTauriDesktopBridge,
  installNativeFileDragReplay,
  installWindowDragRegionHandler,
  isWindowDragRegionPath,
  parseBinaryComputerPreviewFrame,
  parseBrowserAnnotationEvent,
  parseBrowserOpenPanelRequest,
  parseComputerPreviewFrame,
  parseQuitConfirmationRequest,
  type TauriRuntimeAdapter,
} from "./preloadBridge";

function packBinaryPreviewFrame(
  windowId: number,
  seq: number,
  jpeg: readonly number[],
): ArrayBuffer {
  const buf = new ArrayBuffer(16 + jpeg.length);
  const view = new DataView(buf);
  view.setUint32(0, windowId >>> 0, true);
  view.setUint32(4, Math.floor(windowId / 0x100000000) >>> 0, true);
  view.setUint32(8, seq >>> 0, true);
  view.setUint32(12, Math.floor(seq / 0x100000000) >>> 0, true);
  new Uint8Array(buf, 16).set(jpeg);
  return buf;
}

function createMockChannelAdapter() {
  const base = createMockAdapter();
  let nextCallbackId = 100;
  const callbacks = new Map<number, (payload: unknown) => void>();
  const unregisteredIds: number[] = [];

  const adapter: TauriRuntimeAdapter = {
    ...base.adapter,
    registerCallback: (callback) => {
      const id = nextCallbackId++;
      callbacks.set(id, callback);
      return {
        id,
        unregister: () => {
          callbacks.delete(id);
          unregisteredIds.push(id);
        },
      };
    },
  };

  const runCallback = (id: number, payload: unknown) => {
    callbacks.get(id)?.(payload);
  };

  return {
    ...base,
    adapter,
    callbacks,
    unregisteredIds,
    runCallback,
  };
}

function createMockAdapter() {
  const listeners = new Map<string, Set<(payload: unknown) => void>>();
  const invoke = vi.fn<(_command: string, _args?: Record<string, unknown>) => Promise<unknown>>(
    async (_command: string, _args?: Record<string, unknown>) => undefined,
  );
  const adapter: TauriRuntimeAdapter = {
    invoke: invoke as TauriRuntimeAdapter["invoke"],
    listen: (event, handler) => {
      let set = listeners.get(event);
      if (!set) {
        set = new Set();
        listeners.set(event, set);
      }
      set.add(handler);
      return () => {
        set?.delete(handler);
      };
    },
  };
  const emit = (event: string, payload: unknown) => {
    for (const handler of listeners.get(event) ?? []) {
      handler(payload);
    }
  };
  return { adapter, invoke, emit };
}

describe("createTauriDesktopBridge", () => {
  it("exposes synchronous wsUrl, zoomFactor, and storageMigration snapshot without Electron", async () => {
    const { adapter, invoke, emit } = createMockAdapter();
    const snapshot = {
      version: 1 as const,
      exportedAt: "2026-11-05T00:00:00.000Z",
      entries: { "saint:theme": "dark" },
    };
    const bridge = createTauriDesktopBridge(
      {
        wsUrl: "ws://127.0.0.1:41234",
        zoomFactor: 1.25,
        windowTranslucency: "native",
        remoteSshEnabled: true,
        storageMigrationSnapshot: snapshot,
      },
      adapter,
    );

    expect(bridge.getWsUrl()).toBe("ws://127.0.0.1:41234/");
    expect(bridge.getZoomFactor()).toBe(1.25);
    expect(bridge.windowTranslucency).toBe("native");
    expect(bridge.storageMigration.readSnapshot()).toEqual(snapshot);

    // Omitted per user architectural decision: no beta, no browser.vault, no safariAccess
    expect(bridge.beta).toBeUndefined();
    expect(bridge.betaDiagnostics).toBeUndefined();
    expect(bridge.safariAccess).toBeUndefined();
    expect(bridge.browser.vault).toBeUndefined();
    expect(bridge.remoteSsh).toBeDefined();

    await bridge.storageMigration.acknowledgeSnapshot();
    expect(bridge.storageMigration.readSnapshot()).toBeNull();
    expect(invoke).toHaveBeenCalledWith("desktop_storage_migration_acknowledge");

    const zoomSpy = vi.fn();
    bridge.onZoomFactorChange(zoomSpy);
    emit("desktop:zoom-factor-changed", 1.5);
    expect(zoomSpy).toHaveBeenCalledWith(1.5);
    expect(bridge.getZoomFactor()).toBe(1.5);
  });

  it("manages computerPreview subscription demand refcount across listeners", () => {
    const { adapter, invoke, emit } = createMockAdapter();
    const bridge = createTauriDesktopBridge({ wsUrl: null, zoomFactor: 1 }, adapter);

    const seenA: unknown[] = [];
    const seenB: unknown[] = [];
    const unsubA = bridge.computerPreview!.onFrame((frame) => seenA.push(frame));
    const unsubB = bridge.computerPreview!.onFrame((frame) => seenB.push(frame));

    expect(invoke).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenCalledWith("desktop_computer_preview_subscribe");

    emit("computerPreview.frame", { windowId: 42, seq: 1, jpeg: [255, 216, 255] });
    expect(seenA).toHaveLength(1);
    expect(seenB).toHaveLength(1);

    unsubA();
    expect(invoke).toHaveBeenCalledTimes(1);
    unsubB();
    expect(invoke).toHaveBeenCalledTimes(2);
    expect(invoke).toHaveBeenLastCalledWith("desktop_computer_preview_unsubscribe");
  });

  it("validates payload parsers accurately", () => {
    expect(
      parseComputerPreviewFrame({ windowId: 7, seq: 3, jpeg: new Uint8Array([1, 2]) }),
    ).toEqual({
      windowId: 7,
      seq: 3,
      jpeg: new Uint8Array([1, 2]),
    });
    expect(parseComputerPreviewFrame({ windowId: 7, seq: 3, jpeg: [] })).toBeNull();
    expect(parseBrowserOpenPanelRequest({ threadId: "thread-1" })).toEqual({
      threadId: "thread-1",
    });
    expect(parseBrowserOpenPanelRequest({ threadId: "   " })).toBeNull();
    expect(parseQuitConfirmationRequest({ requestId: "req-1", presentation: "in-app" })).toEqual({
      requestId: "req-1",
      presentation: "in-app",
    });
    expect(
      parseBrowserAnnotationEvent({
        kind: "started",
        threadId: "t1",
        tabId: "tab1",
        document: { token: "tok", key: "k", url: "https://example.com" },
        source: { url: "https://example.com", pageTitle: "Example" },
      }),
    ).not.toBeNull();
  });

  it("invokes all 4 Phase 1 shell IPC commands with expected arguments", async () => {
    const { adapter, invoke } = createMockAdapter();
    const bridge = createTauriDesktopBridge({ wsUrl: null, zoomFactor: 1 }, adapter);

    await bridge.showContextMenu([{ id: "copy", label: "Copy" }], { x: 120, y: 240 });
    expect(invoke).toHaveBeenCalledWith("desktop_context_menu", {
      items: [{ id: "copy", label: "Copy" }],
      position: { x: 120, y: 240 },
    });

    await bridge.setMenuShortcuts?.({
      "terminal.new": {
        key: "t",
        metaKey: false,
        ctrlKey: false,
        shiftKey: false,
        altKey: false,
        modKey: true,
      },
      "sidebar.toggle": null,
      "browser.toggle": null,
    });
    expect(invoke).toHaveBeenCalledWith("desktop_set_menu_shortcuts", {
      shortcuts: {
        "terminal.new": {
          key: "t",
          metaKey: false,
          ctrlKey: false,
          shiftKey: false,
          altKey: false,
          modKey: true,
        },
        "sidebar.toggle": null,
        "browser.toggle": null,
      },
    });

    await bridge.clipboard?.writeImagePngDataUrl("data:image/png;base64,AAAA");
    expect(invoke).toHaveBeenCalledWith("desktop_clipboard_write_image", {
      dataUrl: "data:image/png;base64,AAAA",
    });

    bridge.replyQuitConfirmation({
      requestId: "req-42",
      phase: "decision",
      allow: true,
    });
    expect(invoke).toHaveBeenCalledWith("desktop_quit_confirmation_response", {
      response: {
        requestId: "req-42",
        phase: "decision",
        allow: true,
      },
    });
  });

  it("wires Phase 3 remoteSsh, appSnap, audioLevel, and updater IPC commands", async () => {
    const { adapter, invoke } = createMockAdapter();
    const bridge = createTauriDesktopBridge(
      { wsUrl: null, zoomFactor: 1, remoteSshEnabled: true },
      adapter,
    );

    await bridge.remoteSsh!.connect({ host: "devbox", remoteRoot: ".saint-remote" });
    expect(invoke).toHaveBeenCalledWith("desktop_remote_ssh_connect", {
      host: { host: "devbox", remoteRoot: ".saint-remote" },
    });

    await bridge.remoteSsh!.disconnect("devbox");
    expect(invoke).toHaveBeenCalledWith("desktop_remote_ssh_disconnect", { host: "devbox" });

    await bridge.remoteSsh!.stopServer({ host: "devbox" });
    expect(invoke).toHaveBeenCalledWith("desktop_remote_ssh_stop_server", {
      host: { host: "devbox" },
    });

    await bridge.remoteSsh!.testHost!({ host: "devbox", port: 2222 });
    expect(invoke).toHaveBeenCalledWith("desktop_remote_ssh_test_host", {
      host: { host: "devbox", port: 2222 },
    });

    await bridge.remoteSsh!.updateHost!({
      previousHost: "devbox",
      target: { host: "devbox-2", label: "Dev 2" },
    });
    expect(invoke).toHaveBeenCalledWith("desktop_remote_ssh_update_host", {
      input: {
        previousHost: "devbox",
        target: { host: "devbox-2", label: "Dev 2" },
      },
    });

    await bridge.appSnap.captureCurrentApp("req-1");
    expect(invoke).toHaveBeenCalledWith("desktop_appsnap_capture_current_app", {
      requestId: "req-1",
    });

    await bridge.appSnap.openPermissionSettings("screen-recording");
    expect(invoke).toHaveBeenCalledWith("desktop_appsnap_open_permission_settings", {
      pane: "screen-recording",
    });

    await bridge.audioLevel!.setSource("microphone", "mic-1");
    expect(invoke).toHaveBeenCalledWith("desktop_audio_level_set_source", {
      source: "microphone",
      microphoneId: "mic-1",
    });

    await bridge.checkForUpdates();
    expect(invoke).toHaveBeenCalledWith("desktop_update_check");
  });

  it("normalizes serialized Rust Vec<u8> bytes into Uint8Array and filters invalid guide/quit events", async () => {
    const { adapter, invoke, emit } = createMockAdapter();
    invoke.mockImplementation(async (command: string) => {
      if (
        command === "desktop_appsnap_capture_current_app" ||
        command === "desktop_appsnap_capture_window" ||
        command === "desktop_browser_capture_screenshot"
      ) {
        return { name: "shot.png", mimeType: "image/png", bytes: [137, 80, 78, 71] };
      }
      if (command === "desktop_appsnap_list_pending_captures") {
        return [{ id: "cap-1", name: "cap.png", mimeType: "image/png", bytes: [1, 2, 3] }];
      }
      return undefined;
    });

    const bridge = createTauriDesktopBridge({ wsUrl: null, zoomFactor: 1 }, adapter);

    const appCapture = await bridge.appSnap.captureCurrentApp("req-bytes");
    expect(appCapture?.bytes).toBeInstanceOf(Uint8Array);
    expect(Array.from(appCapture!.bytes)).toEqual([137, 80, 78, 71]);

    const winCapture = await bridge.appSnap.captureWindow({ windowId: 1 });
    expect(winCapture.bytes).toBeInstanceOf(Uint8Array);

    const browserShot = await bridge.browser.captureScreenshot({
      threadId: "t1" as never,
      tabId: "tab-1",
    });
    expect(browserShot.bytes).toBeInstanceOf(Uint8Array);

    const pending = await bridge.appSnap.listPendingCaptures();
    expect(pending[0]?.bytes).toBeInstanceOf(Uint8Array);
    expect(Array.from(pending[0]!.bytes)).toEqual([1, 2, 3]);

    const capturedEvents: Array<{ bytes: Uint8Array }> = [];
    bridge.appSnap.onCaptured((cap) => capturedEvents.push(cap));
    emit("desktop:appsnap-captured", { id: "cap-2", bytes: [9, 8, 7] });
    expect(capturedEvents[0]?.bytes).toBeInstanceOf(Uint8Array);

    const guideStates: string[] = [];
    bridge.appSnap.onPermissionGuideState((s) => guideStates.push(s));
    emit("desktop:appsnap-permission-guide-state", "shown");
    emit("desktop:appsnap-permission-guide-state", "closed");
    emit("desktop:appsnap-permission-guide-state", "granted");
    expect(guideStates).toEqual(["closed", "granted"]);

    invoke.mockClear();
    bridge.replyQuitConfirmation({
      requestId: "   ",
      phase: "ready",
      runningCount: 0,
      chats: [],
    });
    bridge.replyQuitConfirmation({
      requestId: "req-1",
      phase: "decision",
      allow: "yes" as unknown as boolean,
    });
    expect(invoke).not.toHaveBeenCalled();
  });

  it("streams binary preview frames over Tauri Channel with in-order reassembly and single-parse fan-out", () => {
    const { adapter, invoke, callbacks, unregisteredIds, runCallback } = createMockChannelAdapter();
    const bridge = createTauriDesktopBridge({ wsUrl: null, zoomFactor: 1 }, adapter);

    const seenA: Array<{ windowId: number; seq: number; jpeg: Uint8Array }> = [];
    const seenB: Array<{ windowId: number; seq: number; jpeg: Uint8Array }> = [];
    const unsubA = bridge.computerPreview!.onFrame((frame) => seenA.push(frame));
    const unsubB = bridge.computerPreview!.onFrame((frame) => seenB.push(frame));

    expect(invoke).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenCalledWith("desktop_computer_preview_subscribe", {
      channel: "__CHANNEL__:100",
    });
    expect(callbacks.has(100)).toBe(true);

    // Out-of-order Tauri v2 channel chunks: index 1 arrives before index 0.
    const frame0Buf = packBinaryPreviewFrame(0x1_0000_002a, 1, [0xff, 0xd8, 0xaa, 0xd9]);
    const frame1Buf = packBinaryPreviewFrame(77, 2, [0xff, 0xd8, 0xbb, 0xd9]);
    const frame2Buf = packBinaryPreviewFrame(77, 3, [0xff, 0xd8, 0xcc, 0xd9]);

    runCallback(100, { message: frame1Buf, index: 1 });
    expect(seenA).toHaveLength(0);
    expect(seenB).toHaveLength(0);

    runCallback(100, { message: frame0Buf, index: 0 });
    expect(seenA).toHaveLength(2);
    expect(seenB).toHaveLength(2);

    // Ordered delivery + 64-bit little-endian windowId + zero-copy buffer view.
    expect(seenA[0]?.windowId).toBe(0x1_0000_002a);
    expect(seenA[0]?.seq).toBe(1);
    expect(Array.from(seenA[0]!.jpeg)).toEqual([0xff, 0xd8, 0xaa, 0xd9]);
    expect(seenA[0]!.jpeg.buffer).toBe(frame0Buf);
    expect(seenA[0]!.jpeg.byteOffset).toBe(16);

    expect(seenA[1]?.windowId).toBe(77);
    expect(seenA[1]?.seq).toBe(2);
    expect(Array.from(seenA[1]!.jpeg)).toEqual([0xff, 0xd8, 0xbb, 0xd9]);

    // Single-parse fan-out: both subscribers receive the exact same parsed frame & Uint8Array instance.
    expect(seenA[0]).toBe(seenB[0]);
    expect(seenA[0]!.jpeg).toBe(seenB[0]!.jpeg);
    expect(seenA[1]).toBe(seenB[1]);

    // Direct ArrayBuffer delivery (without { message, index } wrapper) is also supported.
    runCallback(100, frame2Buf);
    expect(seenA).toHaveLength(3);
    expect(seenA[2]?.seq).toBe(3);
    expect(seenA[2]).toBe(seenB[2]);

    // Refcount teardown: removing first listener keeps channel active; removing last unregisters + unsubscribes.
    unsubA();
    expect(callbacks.has(100)).toBe(true);
    expect(invoke).toHaveBeenCalledTimes(1);

    unsubB();
    expect(callbacks.has(100)).toBe(false);
    expect(unregisteredIds).toEqual([100]);
    expect(invoke).toHaveBeenCalledTimes(2);
    expect(invoke).toHaveBeenLastCalledWith("desktop_computer_preview_unsubscribe");
  });

  it("handles Tauri Channel end envelope and parses jpegBase64 fallback payloads", () => {
    // 1. Base64 fallback payload (`jpegBase64` field) + direct binary parser validation.
    const b64 = btoa(String.fromCharCode(0xff, 0xd8, 0x01, 0x02, 0xff, 0xd9));
    const parsedB64 = parseComputerPreviewFrame({
      windowId: 99,
      seq: 5,
      jpegBase64: b64,
    });
    expect(parsedB64).toEqual({
      windowId: 99,
      seq: 5,
      jpeg: new Uint8Array([0xff, 0xd8, 0x01, 0x02, 0xff, 0xd9]),
    });
    expect(parseComputerPreviewFrame({ windowId: 99, seq: 5, jpegBase64: "" })).toBeNull();
    expect(parseBinaryComputerPreviewFrame(new ArrayBuffer(16))).toBeNull();

    // 2. Fallback event fan-out delivers single parsed frame instance across subscribers.
    const { adapter: fallbackAdapter, emit } = createMockAdapter();
    const fallbackBridge = createTauriDesktopBridge(
      { wsUrl: null, zoomFactor: 1 },
      fallbackAdapter,
    );
    const fanA: unknown[] = [];
    const fanB: unknown[] = [];
    const offA = fallbackBridge.computerPreview!.onFrame((f) => fanA.push(f));
    const offB = fallbackBridge.computerPreview!.onFrame((f) => fanB.push(f));
    emit("computerPreview.frame", { windowId: 12, seq: 4, jpegBase64: b64 });
    expect(fanA).toHaveLength(1);
    expect(fanB).toHaveLength(1);
    expect(fanA[0]).toBe(fanB[0]);
    offA();
    offB();

    // 3. Tauri channel `{ end: true, index }` unregisters callback once pending messages drain.
    const { adapter, callbacks, unregisteredIds, runCallback } = createMockChannelAdapter();
    const bridge = createTauriDesktopBridge({ wsUrl: null, zoomFactor: 1 }, adapter);
    const received: number[] = [];
    const unsub = bridge.computerPreview!.onFrame((f) => received.push(f.seq));
    runCallback(100, { end: true, index: 1 });
    expect(callbacks.has(100)).toBe(true);
    runCallback(100, { message: packBinaryPreviewFrame(5, 11, [1, 2, 3]), index: 0 });
    expect(received).toEqual([11]);
    expect(callbacks.has(100)).toBe(false);
    expect(unregisteredIds).toEqual([100]);
    unsub();
  });
});

function createFakeElement(input: {
  tagName?: string;
  classes?: readonly string[];
  attrs?: Readonly<Record<string, string>>;
  parent?: EventTarget | null;
}) {
  const classes = [...(input.classes ?? [])];
  const attrs = new Map(Object.entries(input.attrs ?? {}));
  return {
    nodeType: 1,
    tagName: (input.tagName ?? "DIV").toUpperCase(),
    parentNode: input.parent ?? null,
    classList: {
      length: classes.length,
      contains: (token: string) => classes.includes(token),
      item: (index: number) => classes[index] ?? null,
    },
    getAttribute: (name: string) => attrs.get(name) ?? null,
    hasAttribute: (name: string) => attrs.has(name),
    style: {
      getPropertyValue: () => "",
    },
  } as unknown as EventTarget;
}

describe("window drag-region bridge", () => {
  it("recognizes empty header space inside .drag-region and excludes interactive/no-drag descendants", () => {
    const header = createFakeElement({ tagName: "DIV", classes: ["drag-region"] });
    const nav = createFakeElement({ tagName: "NAV", parent: header });
    const tabStrip = createFakeElement({
      tagName: "DIV",
      classes: ["surface-content-tabs"],
      parent: nav,
    });
    const tabChip = createFakeElement({
      tagName: "DIV",
      classes: ["[-webkit-app-region:no-drag]"],
      attrs: { "data-surface-tab": "" },
      parent: tabStrip,
    });
    const button = createFakeElement({ tagName: "BUTTON", parent: header });
    const explicitTauriDrag = createFakeElement({
      tagName: "DIV",
      attrs: { "data-tauri-drag-region": "" },
      parent: header,
    });
    const plainDiv = createFakeElement({ tagName: "DIV" });

    expect(isWindowDragRegionPath([nav, header])).toBe(true);
    expect(isWindowDragRegionPath([header])).toBe(true);
    expect(isWindowDragRegionPath([tabChip, tabStrip, nav, header])).toBe(false);
    expect(isWindowDragRegionPath([tabStrip, nav, header])).toBe(false);
    expect(isWindowDragRegionPath([button, header])).toBe(false);
    expect(isWindowDragRegionPath([explicitTauriDrag, header])).toBe(false);
    expect(isWindowDragRegionPath([plainDiv])).toBe(false);
  });

  it("starts native dragging on primary mousedown and follows macOS double-click zoom rules", () => {
    const { adapter, invoke } = createMockAdapter();
    const listeners = new Map<string, Set<EventListener>>();
    const target: {
      addEventListener: (type: string, listener: EventListener) => void;
      removeEventListener: (type: string, listener: EventListener) => void;
    } = {
      addEventListener: (type: string, listener: EventListener) => {
        const set = listeners.get(type) ?? new Set<EventListener>();
        set.add(listener);
        listeners.set(type, set);
      },
      removeEventListener: (type: string, listener: EventListener) => {
        listeners.get(type)?.delete(listener);
      },
    };
    const dispatch = (
      type: "mousedown" | "mouseup",
      path: readonly EventTarget[],
      overrides: Partial<{
        button: number;
        detail: number;
        clientX: number;
        clientY: number;
        metaKey: boolean;
        defaultPrevented: boolean;
      }> = {},
    ) => {
      const preventDefault = vi.fn();
      const stopImmediatePropagation = vi.fn();
      const event = {
        button: 0,
        detail: 1,
        clientX: 400,
        clientY: 20,
        altKey: false,
        ctrlKey: false,
        metaKey: false,
        shiftKey: false,
        defaultPrevented: false,
        target: path[0] ?? null,
        composedPath: () => [...path],
        preventDefault,
        stopImmediatePropagation,
        ...overrides,
      } as unknown as Event;
      for (const listener of listeners.get(type) ?? []) {
        listener(event);
      }
      return { preventDefault, stopImmediatePropagation };
    };

    const header = createFakeElement({ tagName: "DIV", classes: ["drag-region"] });
    const nav = createFakeElement({ tagName: "NAV", parent: header });
    const button = createFakeElement({ tagName: "BUTTON", parent: header });

    const cleanup = installWindowDragRegionHandler(adapter, { platform: "macos", target });

    const single = dispatch("mousedown", [nav, header], { detail: 1 });
    expect(invoke).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenLastCalledWith("desktop_window_start_dragging");
    expect(single.preventDefault).toHaveBeenCalledTimes(1);
    expect(single.stopImmediatePropagation).toHaveBeenCalledTimes(1);

    // Interactive children and modified/secondary clicks do not start dragging.
    dispatch("mousedown", [button, header], { detail: 1 });
    dispatch("mousedown", [nav, header], { button: 2, detail: 1 });
    dispatch("mousedown", [nav, header], { metaKey: true, detail: 1 });
    expect(invoke).toHaveBeenCalledTimes(1);

    // macOS double-click zooms on stationary mouseup, not if dragged away.
    dispatch("mousedown", [nav, header], { detail: 2, clientX: 400, clientY: 20 });
    expect(invoke).toHaveBeenCalledTimes(1);
    dispatch("mouseup", [nav, header], { detail: 2, clientX: 410, clientY: 20 });
    expect(invoke).toHaveBeenCalledTimes(1);

    dispatch("mousedown", [nav, header], { detail: 2, clientX: 400, clientY: 20 });
    dispatch("mouseup", [nav, header], { detail: 2, clientX: 400, clientY: 20 });
    expect(invoke).toHaveBeenCalledTimes(2);
    expect(invoke).toHaveBeenLastCalledWith("desktop_window_toggle_maximize");

    cleanup();
    dispatch("mousedown", [nav, header], { detail: 1 });
    expect(invoke).toHaveBeenCalledTimes(2);
  });
});

describe("installNativeFileDragReplay", () => {
  it("preserves logical coordinates on macOS/Linux, scales physicalCoords on Windows, and exposes directory readers + read errors", async () => {
    const { adapter, invoke, emit } = createMockAdapter();
    invoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
      if (command === "desktop_list_dropped_directory") {
        return [
          {
            path: `${String(args?.path)}/nested.txt`,
            name: "nested.txt",
            isDirectory: false,
            isFile: true,
          },
        ];
      }
      if (command === "desktop_read_dropped_file") {
        if (String(args?.path).includes("huge.bin")) {
          throw new Error("dropped file exceeds maximum inline size (32 MB)");
        }
        return btoa("hello");
      }
      return undefined;
    });

    const dispatched: Array<{
      type: string;
      clientX: number;
      clientY: number;
      dataTransfer: unknown;
    }> = [];
    const targetElement = {
      dispatchEvent: (event: Event) => {
        const mouse = event as MouseEvent & { dataTransfer?: unknown };
        dispatched.push({
          type: mouse.type,
          clientX: mouse.clientX,
          clientY: mouse.clientY,
          dataTransfer: mouse.dataTransfer,
        });
        return true;
      },
    } as unknown as Element;

    const elementFromPoint = vi.fn(() => targetElement);
    vi.stubGlobal("window", { devicePixelRatio: 2 });
    vi.stubGlobal("document", { elementFromPoint });
    if (typeof MouseEvent === "undefined") {
      vi.stubGlobal(
        "MouseEvent",
        class FakeMouseEvent {
          type: string;
          clientX: number;
          clientY: number;
          constructor(type: string, init?: { clientX?: number; clientY?: number }) {
            this.type = type;
            this.clientX = init?.clientX ?? 0;
            this.clientY = init?.clientY ?? 0;
          }
        },
      );
    }

    try {
      installNativeFileDragReplay(adapter);

      // Logical coordinates (macOS/Linux): must NOT divide by devicePixelRatio (2).
      emit("desktop:file-drag", {
        type: "enter",
        files: [{ path: "/tmp/folder", isDirectory: true }],
        x: 600,
        y: 400,
        physicalCoords: false,
      });
      expect(elementFromPoint).toHaveBeenLastCalledWith(600, 400);

      // Physical coordinates (Windows WebView2): MUST divide by devicePixelRatio (2).
      emit("desktop:file-drag", {
        type: "over",
        x: 600,
        y: 400,
        physicalCoords: true,
      });
      expect(elementFromPoint).toHaveBeenLastCalledWith(300, 200);

      // Drop with both a directory and an oversized file whose read fails.
      emit("desktop:file-drag", {
        type: "drop",
        files: [
          { path: "/tmp/folder", isDirectory: true },
          { path: "/tmp/huge.bin", isDirectory: false },
        ],
        x: 500,
        y: 300,
        physicalCoords: false,
      });
      await vi.waitFor(() => expect(dispatched.some((event) => event.type === "drop")).toBe(true));

      const dropEvent = dispatched.find((event) => event.type === "drop")!;
      const dt = dropEvent.dataTransfer as {
        files: Array<File & { __saintDropIsDirectory?: boolean; __saintDropReadError?: string }>;
        items: Array<{
          webkitGetAsEntry: () => {
            isDirectory: boolean;
            createReader?: () => {
              readEntries: (
                cb: (
                  entries: Array<{
                    isFile: boolean;
                    name: string;
                    file: (cb: (f: File) => void) => void;
                  }>,
                ) => void,
              ) => void;
            };
          };
        }>;
      };
      expect(dt.files[0]?.__saintDropIsDirectory).toBe(true);
      expect(dt.files[1]?.__saintDropReadError).toContain("32 MB");

      // Synthetic directory entry exposes working createReader().readEntries() -> child.file().
      const dirEntry = dt.items[0]!.webkitGetAsEntry();
      expect(dirEntry.isDirectory).toBe(true);
      const reader = dirEntry.createReader!();
      const children = await new Promise<
        Array<{ isFile: boolean; name: string; file: (cb: (f: File) => void) => void }>
      >((resolve) => reader.readEntries(resolve));
      expect(children.map((c) => c.name)).toEqual(["nested.txt"]);
      const secondBatch = await new Promise<unknown[]>((resolve) => reader.readEntries(resolve));
      expect(secondBatch).toEqual([]);
      const nestedFile = await new Promise<File>((resolve) => children[0]!.file(resolve));
      expect(nestedFile.name).toBe("nested.txt");
      expect(nestedFile.size).toBe(5);
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it("bridges notifications.setBadgeCount with clamped non-negative integer counts", async () => {
    const { adapter, invoke } = createMockAdapter();
    const bridge = createTauriDesktopBridge(
      { wsUrl: "ws://127.0.0.1:3773", platform: "darwin", zoomFactor: 1 },
      adapter,
    );
    await bridge.notifications.setBadgeCount?.(3.8);
    await bridge.notifications.setBadgeCount?.(-5);
    await bridge.notifications.setBadgeCount?.(0);
    expect(invoke.mock.calls).toEqual([
      ["desktop_notifications_set_badge_count", { count: 3 }],
      ["desktop_notifications_set_badge_count", { count: 0 }],
      ["desktop_notifications_set_badge_count", { count: 0 }],
    ]);
  });
});
