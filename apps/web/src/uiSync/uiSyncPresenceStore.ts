// FILE: uiSyncPresenceStore.ts
// Purpose: Reactive client store for N-device live presence, optional Follow/Mirror mode,
//          remote queued turns visibility, and remote live-typing indicators.
// Layer: UI sync state store

import type { UiSyncClientPresence, UiSyncQueuedTurnEntry } from "@saint/contracts";
import { create } from "zustand";

import { isElectron } from "~/env";
import { randomUUID } from "~/lib/utils";

const CLIENT_ID_STORAGE_KEY = "saint:ui-sync-client-id:v1";
const FOLLOW_MODE_STORAGE_KEY = "saint:ui-sync-follow-mode:v1";

export type UiSyncFollowMode = "off" | "any" | string;

function resolveStableClientId(): string {
  if (typeof window === "undefined") return "ssr";
  try {
    const existing = window.sessionStorage.getItem(CLIENT_ID_STORAGE_KEY);
    if (existing && existing.length > 0) return existing;
    const generated = `${isElectron ? "desktop" : "web"}-${randomUUID().slice(0, 12)}`;
    window.sessionStorage.setItem(CLIENT_ID_STORAGE_KEY, generated);
    return generated;
  } catch {
    return `${isElectron ? "desktop" : "web"}-${randomUUID().slice(0, 12)}`;
  }
}

function readInitialFollowMode(): UiSyncFollowMode {
  if (typeof window === "undefined") return "off";
  try {
    const stored = window.sessionStorage.getItem(FOLLOW_MODE_STORAGE_KEY);
    return stored && stored.length > 0 ? stored : "off";
  } catch {
    return "off";
  }
}

export function detectLocalDeviceMetadata(): {
  readonly deviceLabel: string;
  readonly deviceType: string;
  readonly isPwa: boolean;
} {
  if (typeof window === "undefined" || typeof navigator === "undefined") {
    return { deviceLabel: "Web", deviceType: "Browser", isPwa: false };
  }
  const isPwa =
    (typeof window.matchMedia === "function" &&
      window.matchMedia("(display-mode: standalone)").matches) ||
    (navigator as Navigator & { standalone?: boolean }).standalone === true;
  if (isElectron) {
    return { deviceLabel: "Saint Desktop", deviceType: "Desktop", isPwa: false };
  }
  const ua = navigator.userAgent || "";
  const deviceType = ua.includes("iPhone")
    ? "iPhone"
    : ua.includes("iPad")
      ? "iPad"
      : ua.includes("Android")
        ? "Android"
        : ua.includes("Macintosh") || ua.includes("Mac OS X")
          ? "Mac"
          : ua.includes("Windows")
            ? "Windows"
            : ua.includes("Linux")
              ? "Linux"
              : "Browser";
  const browser = ua.includes("Brave")
    ? "Brave"
    : ua.includes("Edg/") || ua.includes("EdgiOS/") || ua.includes("EdgA/")
      ? "Edge"
      : ua.includes("FxiOS/") || ua.includes("Firefox/")
        ? "Firefox"
        : ua.includes("CriOS/") || ua.includes("Chrome/")
          ? "Chrome"
          : ua.includes("Safari/")
            ? "Safari"
            : null;
  const base = browser ? `${deviceType} · ${browser}` : deviceType;
  return {
    deviceLabel: isPwa ? `${base} (PWA)` : base,
    deviceType,
    isPwa,
  };
}

export interface RemoteDraftEditorInfo {
  readonly editorClientId: string;
  readonly updatedAt: string;
}

interface UiSyncPresenceStoreState {
  readonly selfClientId: string;
  readonly synced: boolean;
  readonly presences: readonly UiSyncClientPresence[];
  /** Default "off" per user preference; explicit toggle lets any device follow another. */
  readonly followMode: UiSyncFollowMode;
  readonly remoteQueuedTurnsByThreadId: Readonly<Record<string, readonly UiSyncQueuedTurnEntry[]>>;
  readonly remoteDraftEditorByThreadId: Readonly<Record<string, RemoteDraftEditorInfo>>;
  setSynced: (synced: boolean) => void;
  setPresences: (presences: readonly UiSyncClientPresence[]) => void;
  setFollowMode: (mode: UiSyncFollowMode) => void;
  setRemoteQueuedTurns: (scopedThreadId: string, turns: readonly UiSyncQueuedTurnEntry[]) => void;
  setAllRemoteQueuedTurns: (
    byThreadId: Readonly<Record<string, readonly UiSyncQueuedTurnEntry[]>>,
  ) => void;
  setRemoteDraftEditor: (scopedThreadId: string, info: RemoteDraftEditorInfo | null) => void;
}

export const useUiSyncPresenceStore = create<UiSyncPresenceStoreState>((set) => ({
  selfClientId: resolveStableClientId(),
  synced: false,
  presences: [],
  followMode: readInitialFollowMode(),
  remoteQueuedTurnsByThreadId: {},
  remoteDraftEditorByThreadId: {},
  setSynced: (synced) => set({ synced }),
  setPresences: (presences) => set({ presences }),
  setFollowMode: (followMode) => {
    try {
      if (typeof window !== "undefined") {
        window.sessionStorage.setItem(FOLLOW_MODE_STORAGE_KEY, followMode);
      }
    } catch {
      // Ignore storage failures.
    }
    set({ followMode });
  },
  setRemoteQueuedTurns: (scopedThreadId, turns) =>
    set((state) => {
      const next = { ...state.remoteQueuedTurnsByThreadId };
      if (turns.length === 0) {
        delete next[scopedThreadId];
      } else {
        next[scopedThreadId] = turns;
      }
      return { remoteQueuedTurnsByThreadId: next };
    }),
  setAllRemoteQueuedTurns: (byThreadId) => set({ remoteQueuedTurnsByThreadId: { ...byThreadId } }),
  setRemoteDraftEditor: (scopedThreadId, info) =>
    set((state) => {
      const next = { ...state.remoteDraftEditorByThreadId };
      if (!info) {
        delete next[scopedThreadId];
      } else {
        next[scopedThreadId] = info;
      }
      return { remoteDraftEditorByThreadId: next };
    }),
}));
