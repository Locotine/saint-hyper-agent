// FILE: preloadBridge.ts
// Purpose: Exposes `window.desktopBridge` inside Tauri v2 WebView without modifying `apps/web`.
// Layer: Desktop Rust -> WebView initialization script bridge
// Depends on: `@saint/contracts` DesktopBridge interface and Tauri v2 `__TAURI_INTERNALS__`.

import type {
  BrowserAnnotationEvent,
  BrowserUseOpenPanelRequest,
  DesktopAgentCursorStyle,
  DesktopBridge,
  DesktopComputerPreviewFrame,
  DesktopQuitConfirmationRequest,
  DesktopQuitConfirmationResponse,
  DesktopWindowTranslucency,
  SaintStorageSnapshot,
} from "@saint/contracts";

export interface TauriBootstrapConfig {
  readonly wsUrl: string | null;
  readonly zoomFactor: number;
  readonly platform?: string | undefined;
  readonly windowTranslucency?: DesktopWindowTranslucency | undefined;
  readonly remoteSshEnabled?: boolean | undefined;
  readonly storageMigrationSnapshot?: SaintStorageSnapshot | null | undefined;
}

export interface TauriCallbackRegistration {
  readonly id: number;
  readonly unregister: () => void;
}

export interface TauriRuntimeAdapter {
  invoke<T = unknown>(command: string, args?: Record<string, unknown>): Promise<T>;
  listen(event: string, handler: (payload: unknown) => void): () => void;
  registerCallback?: (callback: (payload: unknown) => void) => TauriCallbackRegistration | null;
}

declare global {
  interface Window {
    __SAINT_TAURI_BOOT__?: TauriBootstrapConfig;
    __TAURI_INTERNALS__?: {
      invoke: <T = unknown>(command: string, args?: Record<string, unknown>) => Promise<T>;
      transformCallback?: (callback: (payload: unknown) => void, once?: boolean) => number;
      unregisterCallback?: (id: number) => void;
    };
    desktopBridge?: DesktopBridge;
  }
}

function normalizeWsUrl(candidate: unknown): string | null {
  if (typeof candidate !== "string") return null;
  const trimmed = candidate.trim();
  if (trimmed.length === 0) return null;
  try {
    const parsed = new URL(trimmed);
    if (parsed.protocol !== "ws:" && parsed.protocol !== "wss:") return null;
    return parsed.toString();
  } catch {
    return null;
  }
}

const COMPUTER_PREVIEW_BINARY_HEADER_BYTES = 16;
const MAX_PENDING_CHANNEL_CHUNKS = 32;

function decodeBase64Bytes(encoded: string): Uint8Array | null {
  const trimmed = encoded.trim();
  if (trimmed.length === 0) return null;
  try {
    const binary = atob(trimmed);
    const bytes = new Uint8Array(binary.length);
    for (let index = 0; index < binary.length; index += 1) {
      bytes[index] = binary.charCodeAt(index);
    }
    return bytes;
  } catch {
    return null;
  }
}

function computerPreviewFrameBytes(value: unknown): Uint8Array | null {
  if (typeof value === "string") return decodeBase64Bytes(value);
  if (value instanceof Uint8Array) return value;
  if (value instanceof ArrayBuffer) return new Uint8Array(value);
  if (ArrayBuffer.isView(value)) {
    return new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
  }
  if (Array.isArray(value) && value.every((item) => typeof item === "number")) {
    return Uint8Array.from(value);
  }
  if (
    value !== null &&
    typeof value === "object" &&
    (value as { readonly type?: unknown }).type === "Buffer" &&
    Array.isArray((value as { readonly data?: unknown }).data)
  ) {
    return Uint8Array.from((value as { readonly data: readonly number[] }).data);
  }
  return null;
}

export function parseBinaryComputerPreviewFrame(
  value: unknown,
): DesktopComputerPreviewFrame | null {
  let buffer: ArrayBuffer;
  let byteOffset = 0;
  let byteLength = 0;
  if (value instanceof ArrayBuffer) {
    buffer = value;
    byteLength = value.byteLength;
  } else if (ArrayBuffer.isView(value)) {
    buffer = value.buffer as ArrayBuffer;
    byteOffset = value.byteOffset;
    byteLength = value.byteLength;
  } else {
    return null;
  }
  if (byteLength <= COMPUTER_PREVIEW_BINARY_HEADER_BYTES) return null;
  const view = new DataView(buffer, byteOffset, COMPUTER_PREVIEW_BINARY_HEADER_BYTES);
  const windowId = view.getUint32(0, true) + view.getUint32(4, true) * 0x100000000;
  const seq = view.getUint32(8, true) + view.getUint32(12, true) * 0x100000000;
  if (!Number.isFinite(windowId) || !Number.isFinite(seq)) return null;
  const jpeg = new Uint8Array(
    buffer,
    byteOffset + COMPUTER_PREVIEW_BINARY_HEADER_BYTES,
    byteLength - COMPUTER_PREVIEW_BINARY_HEADER_BYTES,
  );
  return { windowId, seq, jpeg };
}

export function parseComputerPreviewFrame(payload: unknown): DesktopComputerPreviewFrame | null {
  if (payload instanceof ArrayBuffer || ArrayBuffer.isView(payload)) {
    return parseBinaryComputerPreviewFrame(payload);
  }
  if (!payload || typeof payload !== "object") return null;
  const frame = payload as Record<string, unknown>;
  if (typeof frame.windowId !== "number" || !Number.isFinite(frame.windowId)) return null;
  if (typeof frame.seq !== "number" || !Number.isFinite(frame.seq)) return null;
  const jpeg = computerPreviewFrameBytes(frame.jpeg ?? frame.jpegBase64);
  if (!jpeg || jpeg.byteLength === 0) return null;
  return { windowId: frame.windowId, seq: frame.seq, jpeg };
}

function createTauriChannelCallback(
  onMessage: (message: unknown) => void,
  onEnd: () => void,
): { readonly handle: (raw: unknown) => void; readonly dispose: () => void } {
  let nextIndex = 0;
  let endIndex: number | null = null;
  let disposed = false;
  const pending = new Map<number, unknown>();

  const dispose = () => {
    if (disposed) return;
    disposed = true;
    pending.clear();
  };

  const finish = () => {
    dispose();
    onEnd();
  };

  const drain = () => {
    while (pending.has(nextIndex)) {
      if (disposed) return;
      const queued = pending.get(nextIndex);
      pending.delete(nextIndex);
      nextIndex += 1;
      onMessage(queued);
    }
    if (!disposed && endIndex !== null && nextIndex >= endIndex) {
      finish();
    }
  };

  const handle = (raw: unknown) => {
    if (disposed) return;
    if (raw instanceof ArrayBuffer || ArrayBuffer.isView(raw)) {
      onMessage(raw);
      return;
    }
    if (raw && typeof raw === "object") {
      const envelope = raw as {
        readonly message?: unknown;
        readonly index?: unknown;
        readonly end?: unknown;
      };
      if (envelope.end === true && typeof envelope.index === "number") {
        endIndex = envelope.index;
        if (nextIndex >= endIndex) {
          finish();
        }
        return;
      }
      if (typeof envelope.index === "number" && "message" in envelope) {
        if (envelope.index < nextIndex) {
          return;
        }
        if (envelope.index === nextIndex) {
          nextIndex += 1;
          onMessage(envelope.message);
          drain();
        } else {
          pending.set(envelope.index, envelope.message);
          if (pending.size > MAX_PENDING_CHANNEL_CHUNKS) {
            let minIndex = Number.POSITIVE_INFINITY;
            for (const key of pending.keys()) {
              if (key < minIndex) minIndex = key;
            }
            if (Number.isFinite(minIndex)) {
              nextIndex = minIndex;
              drain();
            }
          }
        }
        return;
      }
    }
    onMessage(raw);
  };

  return { handle, dispose };
}

export function parseBrowserOpenPanelRequest(payload: unknown): BrowserUseOpenPanelRequest | null {
  if (!payload || typeof payload !== "object") return null;
  const threadId = (payload as { readonly threadId?: unknown }).threadId;
  if (typeof threadId !== "string" || threadId.trim().length === 0) return null;
  return { threadId: threadId as BrowserUseOpenPanelRequest["threadId"] };
}

export function parseBrowserAnnotationEvent(payload: unknown): BrowserAnnotationEvent | null {
  if (!payload || typeof payload !== "object") return null;
  const event = payload as Record<string, unknown>;
  if (
    !["started", "cancelled", "document-changed", "markers-synced", "committed"].includes(
      String(event.kind),
    ) ||
    typeof event.threadId !== "string" ||
    typeof event.tabId !== "string" ||
    !event.document ||
    typeof event.document !== "object" ||
    !event.source ||
    typeof event.source !== "object"
  ) {
    return null;
  }
  const document = event.document as Record<string, unknown>;
  const source = event.source as Record<string, unknown>;
  if (
    typeof document.token !== "string" ||
    typeof document.key !== "string" ||
    typeof document.url !== "string" ||
    typeof source.url !== "string" ||
    typeof source.pageTitle !== "string"
  ) {
    return null;
  }
  return payload as BrowserAnnotationEvent;
}

export function parseQuitConfirmationRequest(
  payload: unknown,
): DesktopQuitConfirmationRequest | null {
  if (!payload || typeof payload !== "object") return null;
  const candidate = payload as Record<string, unknown>;
  if (typeof candidate.requestId !== "string" || candidate.requestId.trim().length === 0) {
    return null;
  }
  if (candidate.presentation !== "native" && candidate.presentation !== "in-app") {
    return null;
  }
  return {
    requestId: candidate.requestId,
    presentation: candidate.presentation,
  };
}

function isValidQuitConfirmationResponse(
  response: unknown,
): response is DesktopQuitConfirmationResponse {
  if (!response || typeof response !== "object") return false;
  const candidate = response as Record<string, unknown>;
  if (typeof candidate.requestId !== "string" || candidate.requestId.trim().length === 0) {
    return false;
  }
  if (candidate.phase === "ready") {
    return true;
  }
  if (candidate.phase === "decision") {
    return typeof candidate.allow === "boolean";
  }
  return false;
}

function normalizeCaptureBytesField<T>(value: T): T {
  if (!value || typeof value !== "object") return value;
  const record = value as Record<string, unknown>;
  const bytes = computerPreviewFrameBytes(record.bytes);
  if (!bytes) return value;
  return { ...record, bytes } as T;
}

export function createDefaultTauriAdapter(): TauriRuntimeAdapter {
  const eventListeners = new Map<string, Set<(payload: unknown) => void>>();

  if (typeof window !== "undefined") {
    window.addEventListener("saint:tauri-event", ((customEvent: Event) => {
      const detail = (customEvent as CustomEvent<{ event: string; payload: unknown }>).detail;
      if (!detail || typeof detail.event !== "string") return;
      const handlers = eventListeners.get(detail.event);
      if (!handlers) return;
      for (const handler of [...handlers]) {
        handler(detail.payload);
      }
    }) as EventListener);
  }

  return {
    invoke: <T = unknown>(command: string, args: Record<string, unknown> = {}): Promise<T> => {
      const internals = typeof window !== "undefined" ? window.__TAURI_INTERNALS__ : undefined;
      if (!internals?.invoke) {
        return Promise.reject(new Error(`Tauri IPC unavailable for command: ${command}`));
      }
      return internals.invoke<T>(command, args);
    },
    listen: (event: string, handler: (payload: unknown) => void): (() => void) => {
      let handlers = eventListeners.get(event);
      if (!handlers) {
        handlers = new Set();
        eventListeners.set(event, handlers);
      }
      handlers.add(handler);
      return () => {
        handlers?.delete(handler);
        if (handlers?.size === 0) {
          eventListeners.delete(event);
        }
      };
    },
    registerCallback: (callback: (payload: unknown) => void): TauriCallbackRegistration | null => {
      const internals = typeof window !== "undefined" ? window.__TAURI_INTERNALS__ : undefined;
      if (!internals?.transformCallback) {
        return null;
      }
      const id = internals.transformCallback(callback, false);
      return {
        id,
        unregister: () => {
          internals.unregisterCallback?.(id);
        },
      };
    },
  };
}

export function createTauriDesktopBridge(
  boot: TauriBootstrapConfig,
  adapter: TauriRuntimeAdapter = createDefaultTauriAdapter(),
): DesktopBridge {
  let currentWsUrl = normalizeWsUrl(boot.wsUrl);
  let currentZoomFactor =
    typeof boot.zoomFactor === "number" && Number.isFinite(boot.zoomFactor) && boot.zoomFactor > 0
      ? boot.zoomFactor
      : 1;
  let cachedStorageSnapshot: SaintStorageSnapshot | null = boot.storageMigrationSnapshot ?? null;
  const computerPreviewListeners = new Set<{
    readonly fn: (frame: DesktopComputerPreviewFrame) => void;
  }>();
  let activePreviewCleanup: (() => void) | null = null;

  const dispatchComputerPreviewFrame = (raw: unknown) => {
    if (computerPreviewListeners.size === 0) return;
    const frame = parseComputerPreviewFrame(raw);
    if (!frame) return;
    for (const entry of Array.from(computerPreviewListeners)) {
      entry.fn(frame);
    }
  };

  // Keep synchronous state updated when Rust broadcasts changes.
  adapter.listen("desktop:ws-url-changed", (payload) => {
    const next = normalizeWsUrl(payload);
    if (next) currentWsUrl = next;
  });
  adapter.listen("desktop:zoom-factor-changed", (payload) => {
    if (typeof payload === "number" && Number.isFinite(payload) && payload > 0) {
      currentZoomFactor = payload;
    }
  });

  const remoteSshBridge: DesktopBridge["remoteSsh"] =
    boot.remoteSshEnabled === true
      ? {
          getState: () => adapter.invoke("desktop_remote_ssh_get_state"),
          connect: (host) => adapter.invoke("desktop_remote_ssh_connect", { host }),
          reconnect: (host) => adapter.invoke("desktop_remote_ssh_reconnect", { host }),
          disconnect: (host) => adapter.invoke("desktop_remote_ssh_disconnect", { host }),
          stopServer: (host) => adapter.invoke("desktop_remote_ssh_stop_server", { host }),
          forget: (host) => adapter.invoke("desktop_remote_ssh_forget", { host }),
          testHost: (host) => adapter.invoke("desktop_remote_ssh_test_host", { host }),
          updateHost: (input) => adapter.invoke("desktop_remote_ssh_update_host", { input }),
          submitPassphrase: (input) =>
            adapter.invoke("desktop_remote_ssh_submit_passphrase", { input }),
          wsUrl: (host) => adapter.invoke("desktop_remote_ssh_ws_url", { host }),
          forwardPort: ({ host, remotePort }) =>
            adapter.invoke("desktop_remote_ssh_forward_port", { host, remotePort }),
          downloadFiles: (input) => adapter.invoke("desktop_remote_ssh_download_files", { input }),
          onState: (listener) =>
            adapter.listen("desktop:remote-ssh-state", (state) => {
              if (typeof state === "object" && state !== null) {
                listener(state as Parameters<typeof listener>[0]);
              }
            }),
        }
      : undefined;

  return {
    ...(remoteSshBridge ? { remoteSsh: remoteSshBridge } : {}),
    getWsUrl: () => currentWsUrl,
    getPathForFile: (file: File) => {
      const candidate = (file as File & { readonly path?: unknown }).path;
      return typeof candidate === "string" && candidate.trim().length > 0 ? candidate : null;
    },
    pickFolder: () => adapter.invoke("desktop_pick_folder"),
    saveFile: (input) => adapter.invoke("desktop_save_file", { input }),
    confirm: (message) => adapter.invoke("desktop_confirm", { message }),
    setTheme: (theme) => adapter.invoke("desktop_set_theme", { theme }),
    setWindowMaterial: (input) => adapter.invoke("desktop_set_window_material", { input }),
    ...(boot.windowTranslucency === "native" || boot.windowTranslucency === "compositor"
      ? { windowTranslucency: boot.windowTranslucency }
      : {}),
    showContextMenu: (items, position) =>
      adapter.invoke("desktop_context_menu", { items, position: position ?? null }),
    openExternal: (url) => adapter.invoke("desktop_open_external", { url }),
    showInFolder: (path) => adapter.invoke("desktop_show_in_folder", { path }),
    shell: {
      showInFolder: (path) => adapter.invoke("desktop_show_in_folder", { path }),
    },
    clipboard: {
      writeImagePngDataUrl: (dataUrl) =>
        adapter.invoke("desktop_clipboard_write_image", { dataUrl }),
      readImagePngDataUrl: () => adapter.invoke("desktop_clipboard_read_image_png"),
    },
    windowControls: {
      minimize: () => adapter.invoke("desktop_window_minimize"),
      toggleMaximize: () => adapter.invoke("desktop_window_toggle_maximize"),
      close: () => adapter.invoke("desktop_window_close"),
      getState: () => adapter.invoke("desktop_window_get_state"),
      onState: (listener) =>
        adapter.listen("desktop:window-state", (state) => {
          if (typeof state === "object" && state !== null) {
            listener(state as Parameters<typeof listener>[0]);
          }
        }),
    },
    customTitleBar: {
      getState: () => adapter.invoke("desktop_custom_title_bar_get_state"),
      setPreference: (enabled) =>
        adapter.invoke("desktop_custom_title_bar_set_preference", { enabled }),
      relaunch: () => adapter.invoke("desktop_custom_title_bar_relaunch"),
    },
    computerPreview: {
      onFrame: (listener) => {
        const entry = { fn: listener };
        computerPreviewListeners.add(entry);
        if (computerPreviewListeners.size === 1) {
          let registration: TauriCallbackRegistration | null = null;
          let channelCallback: {
            readonly handle: (raw: unknown) => void;
            readonly dispose: () => void;
          } | null = null;
          if (adapter.registerCallback) {
            channelCallback = createTauriChannelCallback(dispatchComputerPreviewFrame, () => {
              registration?.unregister();
            });
            registration = adapter.registerCallback(channelCallback.handle);
          }
          if (registration && channelCallback) {
            const activeReg = registration;
            const activeCb = channelCallback;
            activePreviewCleanup = () => {
              activeCb.dispose();
              activeReg.unregister();
            };
            void adapter
              .invoke("desktop_computer_preview_subscribe", {
                channel: `__CHANNEL__:${activeReg.id}`,
              })
              .catch(() => {});
          } else {
            activePreviewCleanup = adapter.listen(
              "computerPreview.frame",
              dispatchComputerPreviewFrame,
            );
            void adapter.invoke("desktop_computer_preview_subscribe").catch(() => {});
          }
        }
        let released = false;
        return () => {
          if (released) return;
          released = true;
          computerPreviewListeners.delete(entry);
          if (computerPreviewListeners.size === 0) {
            activePreviewCleanup?.();
            activePreviewCleanup = null;
            void adapter.invoke("desktop_computer_preview_unsubscribe").catch(() => {});
          }
        };
      },
    },
    computer: {
      setCursorStyle: (style: DesktopAgentCursorStyle | null) =>
        adapter.invoke("desktop_computer_set_cursor_style", { style }),
    },
    audioLevel: {
      setSource: (source, microphoneId) =>
        adapter.invoke("desktop_audio_level_set_source", {
          source,
          microphoneId: microphoneId ?? null,
        }),
      listMicrophones: () => adapter.invoke("desktop_audio_level_list_microphones"),
      onLevel: (listener) =>
        adapter.listen("desktop:audio-level", (level) => {
          if (typeof level === "number" && Number.isFinite(level)) {
            listener(level);
          }
        }),
    },
    onMenuAction: (listener) =>
      adapter.listen("desktop:menu-action", (action) => {
        if (typeof action === "string") listener(action);
      }),
    setMenuShortcuts: (shortcuts) => adapter.invoke("desktop_set_menu_shortcuts", { shortcuts }),
    onQuitConfirmationRequest: (listener) =>
      adapter.listen("desktop:quit-confirmation-request", (payload) => {
        const request = parseQuitConfirmationRequest(payload);
        if (request) listener(request);
      }),
    replyQuitConfirmation: (response: DesktopQuitConfirmationResponse) => {
      if (!isValidQuitConfirmationResponse(response)) return;
      void adapter.invoke("desktop_quit_confirmation_response", { response }).catch(() => {});
    },
    getZoomFactor: () => currentZoomFactor,
    onZoomFactorChange: (listener) =>
      adapter.listen("desktop:zoom-factor-changed", (factor) => {
        if (typeof factor === "number" && Number.isFinite(factor) && factor > 0) {
          currentZoomFactor = factor;
          listener(factor);
        }
      }),
    getUpdateState: () => adapter.invoke("desktop_update_get_state"),
    checkForUpdates: () => adapter.invoke("desktop_update_check"),
    downloadUpdate: () => adapter.invoke("desktop_update_download"),
    installUpdate: () => adapter.invoke("desktop_update_install"),
    onUpdateState: (listener) =>
      adapter.listen("desktop:update-state", (state) => {
        if (typeof state === "object" && state !== null) {
          listener(state as Parameters<typeof listener>[0]);
        }
      }),
    lanRelay: {
      getState: () => adapter.invoke("desktop_lan_relay_get_state"),
      setEnabled: (input) => adapter.invoke("desktop_lan_relay_set_enabled", { input }),
      rotatePairingToken: () => adapter.invoke("desktop_lan_relay_rotate_pairing_token"),
      renameSession: (input) => adapter.invoke("desktop_lan_relay_rename_session", { input }),
      revokeSession: (input) => adapter.invoke("desktop_lan_relay_revoke_session", { input }),
      revokeAllSessions: () => adapter.invoke("desktop_lan_relay_revoke_all_sessions"),
      onState: (listener) =>
        adapter.listen("desktop:lan-relay-state", (state) => {
          if (typeof state === "object" && state !== null) {
            listener(state as Parameters<typeof listener>[0]);
          }
        }),
    },
    notifications: {
      isSupported: () => adapter.invoke("desktop_notifications_is_supported"),
      show: (input) => adapter.invoke("desktop_notifications_show", { input }),
      setBadgeCount: (count) =>
        adapter.invoke("desktop_notifications_set_badge_count", {
          count: Math.max(0, Math.floor(count)),
        }),
    },
    appSnap: {
      captureCurrentApp: async (requestId) =>
        normalizeCaptureBytesField(
          await adapter.invoke("desktop_appsnap_capture_current_app", { requestId }),
        ),
      cancelCapture: (requestId) => adapter.invoke("desktop_appsnap_cancel_capture", { requestId }),
      getState: (permissions) =>
        adapter.invoke("desktop_appsnap_get_state", { permissions: permissions ?? null }),
      setEnabled: (enabled) => adapter.invoke("desktop_appsnap_set_enabled", { enabled }),
      checkShortcut: (shortcut) => adapter.invoke("desktop_appsnap_check_shortcut", { shortcut }),
      setShortcut: (shortcut) => adapter.invoke("desktop_appsnap_set_shortcut", { shortcut }),
      requestPermissions: (permissions) =>
        adapter.invoke("desktop_appsnap_request_permissions", { permissions: permissions ?? null }),
      startPermissionSetup: (permissions) =>
        adapter.invoke("desktop_appsnap_start_permission_setup", { permissions }),
      listPendingCaptures: async () => {
        const captures = await adapter.invoke<unknown>("desktop_appsnap_list_pending_captures");
        return Array.isArray(captures)
          ? (captures.map((item) => normalizeCaptureBytesField(item)) as Awaited<
              ReturnType<DesktopBridge["appSnap"]["listPendingCaptures"]>
            >)
          : [];
      },
      acknowledgeCapture: (captureId) =>
        adapter.invoke("desktop_appsnap_acknowledge_capture", { captureId }),
      listWindows: () => adapter.invoke("desktop_appsnap_list_windows"),
      captureWindow: async (input) =>
        normalizeCaptureBytesField(
          await adapter.invoke("desktop_appsnap_capture_window", { input }),
        ),
      openPermissionSettings: (pane) =>
        adapter.invoke("desktop_appsnap_open_permission_settings", { pane }),
      restartApp: () => adapter.invoke("desktop_appsnap_restart_app"),
      showPermissionGuide: (pane) =>
        adapter.invoke("desktop_appsnap_show_permission_guide", { pane }),
      hidePermissionGuide: () => adapter.invoke("desktop_appsnap_hide_permission_guide"),
      onPermissionGuideState: (listener) =>
        adapter.listen("desktop:appsnap-permission-guide-state", (state) => {
          if (state === "closed" || state === "granted") {
            listener(state);
          }
        }),
      onCaptured: (listener) =>
        adapter.listen("desktop:appsnap-captured", (capture) => {
          if (typeof capture === "object" && capture !== null) {
            listener(normalizeCaptureBytesField(capture) as Parameters<typeof listener>[0]);
          }
        }),
      onError: (listener) =>
        adapter.listen("desktop:appsnap-error", (error) => {
          if (typeof error === "object" && error !== null) {
            listener(error as Parameters<typeof listener>[0]);
          }
        }),
      onState: (listener) =>
        adapter.listen("desktop:appsnap-state", (state) => {
          if (typeof state === "object" && state !== null) {
            listener(state as Parameters<typeof listener>[0]);
          }
        }),
    },
    storageMigration: {
      readSnapshot: () => cachedStorageSnapshot,
      acknowledgeSnapshot: async () => {
        cachedStorageSnapshot = null;
        await adapter.invoke("desktop_storage_migration_acknowledge");
      },
    },
    server: {
      transcribeVoice: (input) => adapter.invoke("desktop_server_transcribe_voice", { input }),
    },
    browser: {
      open: (input) => adapter.invoke("desktop_browser_open", { input }),
      close: (input) => adapter.invoke("desktop_browser_close", { input }),
      hide: (input) => adapter.invoke("desktop_browser_hide", { input }),
      getState: (input) => adapter.invoke("desktop_browser_get_state", { input }),
      setPanelBounds: (input) => adapter.invoke("desktop_browser_set_bounds", { input }),
      attachWebview: (input) => adapter.invoke("desktop_browser_attach_webview", { input }),
      detachWebview: (input) => adapter.invoke("desktop_browser_detach_webview", { input }),
      copyLink: (input) => adapter.invoke("desktop_browser_request_copy_link", { input }),
      copyScreenshotToClipboard: (input) =>
        adapter.invoke("desktop_browser_copy_screenshot_to_clipboard", { input }),
      captureScreenshot: async (input) =>
        normalizeCaptureBytesField(
          await adapter.invoke("desktop_browser_capture_screenshot", { input }),
        ),
      capturePreview: (input) => adapter.invoke("desktop_browser_capture_preview", { input }),
      navigate: (input) => adapter.invoke("desktop_browser_navigate", { input }),
      reload: (input) => adapter.invoke("desktop_browser_reload", { input }),
      goBack: (input) => adapter.invoke("desktop_browser_go_back", { input }),
      goForward: (input) => adapter.invoke("desktop_browser_go_forward", { input }),
      newTab: (input) => adapter.invoke("desktop_browser_new_tab", { input }),
      closeTab: (input) => adapter.invoke("desktop_browser_close_tab", { input }),
      selectTab: (input) => adapter.invoke("desktop_browser_select_tab", { input }),
      openDevTools: (input) => adapter.invoke("desktop_browser_open_devtools", { input }),
      annotations: {
        start: (input) => adapter.invoke("desktop_browser_annotations_start", { input }),
        cancel: (input) => adapter.invoke("desktop_browser_annotations_cancel", { input }),
        syncMarkers: (input) =>
          adapter.invoke("desktop_browser_annotations_sync_markers", { input }),
        onEvent: (listener) =>
          adapter.listen("desktop:browser-annotations-event", (payload) => {
            const parsed = parseBrowserAnnotationEvent(payload);
            if (parsed) listener(parsed);
          }),
      },
      onState: (listener) =>
        adapter.listen("desktop:browser-state", (state) => {
          if (typeof state === "object" && state !== null) {
            listener(state as Parameters<typeof listener>[0]);
          }
        }),
      onBrowserUseOpenPanelRequest: (listener) =>
        adapter.listen("desktop:browser-use-request-open-panel", (payload) => {
          const parsed = parseBrowserOpenPanelRequest(payload);
          if (parsed) listener(parsed);
        }),
      onBrowserCopyLink: (listener) =>
        adapter.listen("desktop:browser-copy-link", (payload) => {
          if (typeof payload === "object" && payload !== null) {
            listener(payload as Parameters<typeof listener>[0]);
          }
        }),
    },
  } satisfies DesktopBridge;
}

interface NativeDragFile {
  readonly path: string;
  readonly isDirectory: boolean;
}

interface NativeDroppedDirectoryEntry {
  readonly path: string;
  readonly name: string;
  readonly isDirectory: boolean;
  readonly isFile: boolean;
}

interface NativeDragPayload {
  readonly type: "enter" | "over" | "drop" | "leave";
  readonly files?: readonly NativeDragFile[];
  readonly x?: number;
  readonly y?: number;
  /** True only when coordinates come from a physical-pixel backend (Windows WebView2). */
  readonly physicalCoords?: boolean;
}

const DROP_MIME_BY_EXTENSION: Record<string, string> = {
  png: "image/png",
  jpg: "image/jpeg",
  jpeg: "image/jpeg",
  gif: "image/gif",
  webp: "image/webp",
  svg: "image/svg+xml",
  pdf: "application/pdf",
  txt: "text/plain",
  md: "text/markdown",
  json: "application/json",
};

function decodeBase64ToBytes(base64: string): Uint8Array<ArrayBuffer> {
  const binary = atob(base64);
  const bytes = new Uint8Array(new ArrayBuffer(binary.length));
  for (let index = 0; index < binary.length; index += 1) {
    bytes[index] = binary.charCodeAt(index);
  }
  return bytes;
}

function droppedFile(
  entry: NativeDragFile,
  bytes: BlobPart[],
  options?: { readonly readError?: string | undefined },
): File {
  const name = entry.path.split(/[\\/]/).pop() || entry.path;
  const extension = name.includes(".") ? (name.split(".").pop() ?? "").toLowerCase() : "";
  const type = entry.isDirectory ? "" : (DROP_MIME_BY_EXTENSION[extension] ?? "");
  const file = new File(bytes, name, { type });
  // The bridge's getPathForFile reads this, as Electron's File.path did.
  Object.defineProperty(file, "path", { value: entry.path });
  if (entry.isDirectory) {
    Object.defineProperty(file, "__saintDropIsDirectory", { value: true });
  }
  if (options?.readError) {
    Object.defineProperty(file, "__saintDropReadError", { value: options.readError });
  }
  return file;
}

function createSyntheticFileSystemEntry(
  adapter: TauriRuntimeAdapter,
  entry: { readonly path: string; readonly name: string; readonly isDirectory: boolean },
  preloadedFile?: File,
) {
  if (entry.isDirectory) {
    return {
      isDirectory: true,
      isFile: false,
      name: entry.name,
      createReader: () => {
        let exhausted = false;
        return {
          readEntries: (success: (entries: unknown[]) => void, error?: (err: unknown) => void) => {
            if (exhausted) {
              success([]);
              return;
            }
            exhausted = true;
            void adapter
              .invoke<NativeDroppedDirectoryEntry[]>("desktop_list_dropped_directory", {
                path: entry.path,
              })
              .then((children) => {
                success(
                  (Array.isArray(children) ? children : []).map((child) =>
                    createSyntheticFileSystemEntry(adapter, {
                      path: child.path,
                      name: child.name,
                      isDirectory: child.isDirectory,
                    }),
                  ),
                );
              })
              .catch((err: unknown) => {
                error?.(err instanceof Error ? err : new Error(String(err)));
              });
          },
        };
      },
    };
  }
  return {
    isDirectory: false,
    isFile: true,
    name: entry.name,
    file: (success: (file: File) => void, error?: (err: unknown) => void) => {
      if (preloadedFile) {
        const readError = (preloadedFile as File & { __saintDropReadError?: string })
          .__saintDropReadError;
        if (readError) {
          error?.(new Error(readError));
          return;
        }
        success(preloadedFile);
        return;
      }
      void adapter
        .invoke<string>("desktop_read_dropped_file", { path: entry.path })
        .then((base64) => {
          success(
            droppedFile({ path: entry.path, isDirectory: false }, [decodeBase64ToBytes(base64)]),
          );
        })
        .catch((err: unknown) => {
          error?.(err instanceof Error ? err : new Error(String(err)));
        });
    },
  };
}

function dragDataTransfer(
  adapter: TauriRuntimeAdapter,
  entries: readonly NativeDragFile[],
  files: readonly File[],
  isDropEvent: boolean,
) {
  return {
    types: ["Files"],
    files,
    items: files.map((file, index) => {
      const entry = entries[index];
      return {
        kind: "file",
        type: file.type,
        getAsFile: () => file,
        webkitGetAsEntry: () =>
          entry
            ? createSyntheticFileSystemEntry(
                adapter,
                { path: entry.path, name: file.name, isDirectory: entry.isDirectory },
                isDropEvent && !entry.isDirectory ? file : undefined,
              )
            : {
                isDirectory: false,
                isFile: true,
                name: file.name,
              },
      };
    }),
    dropEffect: "none",
    effectAllowed: "all",
    getData: () => "",
    setData: () => {},
    clearData: () => {},
  };
}

/**
 * WebKitGTK hands the page no files for an OS drop, so the native handler takes the drop and
 * this replays it as DOM drag events on the element under the pointer: the page's own HTML5
 * drop zones (composer, Explorer, folder pickers) keep working unchanged.
 */
export function installNativeFileDragReplay(adapter: TauriRuntimeAdapter): void {
  let entries: readonly NativeDragFile[] = [];
  let placeholders: File[] = [];
  let target: Element | null = null;

  const pointAt = (payload: NativeDragPayload) => {
    // Only Windows WebView2 delivers physical pixels; macOS WKWebView and Linux WebKitGTK
    // already emit logical coordinates in CSS pixels.
    const ratio = payload.physicalCoords ? window.devicePixelRatio || 1 : 1;
    const clientX = (payload.x ?? 0) / ratio;
    const clientY = (payload.y ?? 0) / ratio;
    return { clientX, clientY, element: document.elementFromPoint(clientX, clientY) };
  };
  const fire = (
    element: Element | null,
    type: string,
    files: readonly File[],
    point: { clientX: number; clientY: number },
    relatedTarget: Element | null = null,
    isDropEvent = false,
  ): void => {
    if (!element) return;
    const event = new MouseEvent(type, { bubbles: true, cancelable: true, ...point });
    Object.defineProperty(event, "dataTransfer", {
      value: dragDataTransfer(adapter, entries, files, isDropEvent),
    });
    Object.defineProperty(event, "relatedTarget", { value: relatedTarget });
    element.dispatchEvent(event);
  };

  adapter.listen("desktop:file-drag", (raw) => {
    const payload = raw as NativeDragPayload;
    if (payload.type === "leave") {
      fire(target, "dragleave", placeholders, { clientX: 0, clientY: 0 });
      target = null;
      return;
    }
    if (payload.files) {
      entries = payload.files;
      placeholders = entries.map((entry) => droppedFile(entry, []));
    }
    const point = pointAt(payload);
    if (payload.type === "drop") {
      const dropEntries = entries;
      const dropTarget = point.element;
      target = null;
      void Promise.all(
        dropEntries.map(async (entry) => {
          if (entry.isDirectory) return droppedFile(entry, []);
          try {
            const base64 = await adapter.invoke<string>("desktop_read_dropped_file", {
              path: entry.path,
            });
            return droppedFile(entry, [decodeBase64ToBytes(base64)]);
          } catch (error: unknown) {
            // Keep path metadata intact for path-mention flows, while marking the read error
            // so upload handlers report it instead of silently writing a 0-byte file.
            const readError =
              error instanceof Error
                ? error.message
                : String(error || "Could not read dropped file.");
            return droppedFile(entry, [], { readError });
          }
        }),
      )
        .then((files) => fire(dropTarget, "drop", files, point, null, true))
        .catch((error: unknown) => console.error("[saint] file drop failed", error));
      return;
    }
    if (point.element !== target) {
      fire(target, "dragleave", placeholders, point, point.element);
      fire(point.element, "dragenter", placeholders, point, target);
      target = point.element;
    }
    fire(target, "dragover", placeholders, point);
  });
}

const DRAG_REGION_BLOCKING_TAGS = new Set([
  "A",
  "BUTTON",
  "INPUT",
  "LABEL",
  "SELECT",
  "SUMMARY",
  "TEXTAREA",
]);

const DRAG_REGION_BLOCKING_ROLES = new Set([
  "button",
  "checkbox",
  "combobox",
  "link",
  "listbox",
  "menuitem",
  "option",
  "radio",
  "slider",
  "switch",
  "tab",
  "textbox",
]);

function isElementLike(value: unknown): value is Element {
  return (
    typeof value === "object" &&
    value !== null &&
    "nodeType" in value &&
    (value as { nodeType: unknown }).nodeType === 1 &&
    "tagName" in value &&
    "getAttribute" in value
  );
}

function hasNoDragClass(el: Element): boolean {
  const classList = el.classList;
  if (!classList) return false;
  if (classList.contains("surface-content-tabs")) return true;
  for (let index = 0; index < classList.length; index += 1) {
    const token = classList.item(index);
    if (token && token.includes("no-drag")) return true;
  }
  return false;
}

function isBlockingDragElement(el: Element): boolean {
  if (DRAG_REGION_BLOCKING_TAGS.has(el.tagName.toUpperCase())) return true;
  const contentEditable = el.getAttribute("contenteditable");
  if (contentEditable !== null && contentEditable !== "false") return true;
  const tabIndex = el.getAttribute("tabindex");
  if (tabIndex !== null && tabIndex !== "-1") return true;
  const role = el.getAttribute("role");
  if (role !== null && DRAG_REGION_BLOCKING_ROLES.has(role.toLowerCase())) return true;
  if (el.hasAttribute("data-surface-tab") || el.hasAttribute("data-no-drag")) return true;
  if (hasNoDragClass(el)) return true;
  const inlineStyle = (el as HTMLElement).style;
  if (
    inlineStyle &&
    typeof inlineStyle.getPropertyValue === "function" &&
    inlineStyle.getPropertyValue("-webkit-app-region").trim() === "no-drag"
  ) {
    return true;
  }
  return false;
}

function resolveEventPath(event: {
  composedPath?: () => EventTarget[];
  target: EventTarget | null;
}): EventTarget[] {
  if (typeof event.composedPath === "function") {
    const path = event.composedPath();
    if (path.length > 0) return path;
  }
  const path: EventTarget[] = [];
  let current: Node | null =
    event.target && typeof event.target === "object" && "nodeType" in event.target
      ? (event.target as Node)
      : null;
  while (current) {
    path.push(current);
    current = current.parentNode;
  }
  return path;
}

/**
 * Mirrors Electron's `.drag-region` CSS rules (`apps/web/src/index.css`) for Tauri WebViews
 * (WKWebView / WebKitGTK / WebView2), where `-webkit-app-region: drag` is ignored or dropped
 * after focus changes on macOS Overlay titlebars.
 */
export function isWindowDragRegionPath(path: ReadonlyArray<EventTarget>): boolean {
  for (const node of path) {
    if (!isElementLike(node)) continue;
    // Let Tauri's own drag script own explicit `data-tauri-drag-region` elements so we never
    // trigger a duplicate start_dragging/toggle_maximize call.
    if (node.hasAttribute("data-tauri-drag-region")) return false;
    if (isBlockingDragElement(node)) return false;
    if (node.classList?.contains("drag-region")) return true;
  }
  return false;
}

function isMacOsPlatform(platformOverride?: string): boolean {
  if (platformOverride) {
    const normalized = platformOverride.toLowerCase();
    return normalized === "macos" || normalized === "darwin";
  }
  if (typeof navigator === "undefined") return false;
  return /mac/i.test(navigator.platform || navigator.userAgent || "");
}

/**
 * Bridges `.drag-region` mousedown/double-click gestures to native Tauri window dragging so
 * frameless/overlay titlebars remain draggable across focus changes (e.g. macOS Cmd+Tab).
 */
export interface DragRegionEventTarget {
  addEventListener(type: string, listener: EventListener): void;
  removeEventListener(type: string, listener: EventListener): void;
}

export function installWindowDragRegionHandler(
  adapter: TauriRuntimeAdapter,
  options?: {
    readonly platform?: string | undefined;
    readonly target?: DragRegionEventTarget | undefined;
  },
): () => void {
  const eventTarget = options?.target ?? (typeof document !== "undefined" ? document : null);
  if (!eventTarget) return () => {};

  const isMac = isMacOsPlatform(options?.platform);
  let macDoubleClickPoint: { readonly x: number; readonly y: number } | null = null;

  const handleMouseDown = (rawEvent: Event) => {
    const event = rawEvent as MouseEvent;
    macDoubleClickPoint = null;
    if (
      event.defaultPrevented ||
      event.button !== 0 ||
      event.altKey ||
      event.ctrlKey ||
      event.metaKey ||
      event.shiftKey ||
      (event.detail !== 1 && event.detail !== 2)
    ) {
      return;
    }
    if (!isWindowDragRegionPath(resolveEventPath(event))) {
      return;
    }

    // Match macOS native titlebar zoom behavior (Tauri issue #8306): maximize on mouseup only
    // when the pointer did not move between double-click mousedown and mouseup.
    if (isMac && event.detail === 2) {
      macDoubleClickPoint = { x: event.clientX, y: event.clientY };
      return;
    }

    event.preventDefault();
    event.stopImmediatePropagation();
    const command =
      event.detail === 2 ? "desktop_window_toggle_maximize" : "desktop_window_start_dragging";
    void adapter.invoke(command).catch(() => undefined);
  };

  const handleMouseUp = (rawEvent: Event) => {
    if (!isMac || macDoubleClickPoint === null) return;
    const origin = macDoubleClickPoint;
    macDoubleClickPoint = null;
    const event = rawEvent as MouseEvent;
    if (
      event.button !== 0 ||
      event.detail !== 2 ||
      event.clientX !== origin.x ||
      event.clientY !== origin.y
    ) {
      return;
    }
    if (!isWindowDragRegionPath(resolveEventPath(event))) {
      return;
    }
    void adapter.invoke("desktop_window_toggle_maximize").catch(() => undefined);
  };

  eventTarget.addEventListener("mousedown", handleMouseDown);
  if (isMac) {
    eventTarget.addEventListener("mouseup", handleMouseUp);
  }

  return () => {
    eventTarget.removeEventListener("mousedown", handleMouseDown);
    if (isMac) {
      eventTarget.removeEventListener("mouseup", handleMouseUp);
    }
  };
}

if (typeof window !== "undefined" && !window.desktopBridge) {
  const boot = window.__SAINT_TAURI_BOOT__ ?? {
    wsUrl: null,
    zoomFactor: 1,
  };
  const adapter = createDefaultTauriAdapter();
  window.desktopBridge = createTauriDesktopBridge(boot, adapter);
  installNativeFileDragReplay(adapter);
  installWindowDragRegionHandler(adapter, { platform: boot.platform });
}
