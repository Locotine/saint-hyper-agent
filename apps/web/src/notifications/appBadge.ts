// FILE: appBadge.ts
// Purpose: Tracks unread completed/attention threads across local and remote hosts
//          and synchronizes the OS app icon badge count across macOS, Windows, Linux
//          (via desktopBridge) and web/PWA badging APIs.
// Layer: Notification runtime
// Exports: AppBadgeController, createAppBadgeController, appBadgeController

interface BadgingNavigator {
  setAppBadge?: (contents?: number) => Promise<void>;
  clearAppBadge?: () => Promise<void>;
}

export interface AppBadgeSink {
  readonly applyCount: (count: number) => void;
}

export function createDefaultAppBadgeSink(): AppBadgeSink {
  return {
    applyCount(count: number) {
      const normalized = Math.max(0, Math.floor(count));
      if (typeof window !== "undefined") {
        const setDesktopBadge = window.desktopBridge?.notifications?.setBadgeCount;
        if (typeof setDesktopBadge === "function") {
          void Promise.resolve(setDesktopBadge(normalized)).catch(() => undefined);
          return;
        }
      }
      if (typeof navigator !== "undefined") {
        const badgingNav = navigator as Navigator & BadgingNavigator;
        if (normalized > 0 && typeof badgingNav.setAppBadge === "function") {
          void Promise.resolve(badgingNav.setAppBadge(normalized)).catch(() => undefined);
        } else if (normalized === 0 && typeof badgingNav.clearAppBadge === "function") {
          void Promise.resolve(badgingNav.clearAppBadge()).catch(() => undefined);
        }
      }
    },
  };
}

export interface AppBadgeController {
  readonly markUnread: (threadRouteId: string) => void;
  readonly clearThreads: (threadRouteIds: Iterable<string>) => void;
  readonly clearAll: () => void;
  readonly setEnabled: (enabled: boolean) => void;
  readonly getCount: () => number;
  readonly getUnreadThreadIds: () => ReadonlySet<string>;
}

export function createAppBadgeController(
  sink: AppBadgeSink = createDefaultAppBadgeSink(),
): AppBadgeController {
  const unreadThreadIds = new Set<string>();
  let enabled = true;
  let lastAppliedCount: number | null = null;

  const sync = () => {
    const nextCount = enabled ? unreadThreadIds.size : 0;
    if (lastAppliedCount === nextCount) {
      return;
    }
    lastAppliedCount = nextCount;
    sink.applyCount(nextCount);
  };

  return {
    markUnread(threadRouteId: string) {
      const trimmed = threadRouteId.trim();
      if (!enabled || trimmed.length === 0) {
        return;
      }
      unreadThreadIds.add(trimmed);
      sync();
    },
    clearThreads(threadRouteIds: Iterable<string>) {
      let changed = false;
      for (const id of threadRouteIds) {
        if (unreadThreadIds.delete(id)) {
          changed = true;
        }
      }
      if (changed) {
        sync();
      }
    },
    clearAll() {
      if (unreadThreadIds.size === 0 && lastAppliedCount === 0) {
        return;
      }
      unreadThreadIds.clear();
      sync();
    },
    setEnabled(nextEnabled: boolean) {
      if (enabled === nextEnabled) {
        return;
      }
      enabled = nextEnabled;
      if (!enabled) {
        unreadThreadIds.clear();
      }
      sync();
    },
    getCount() {
      return enabled ? unreadThreadIds.size : 0;
    },
    getUnreadThreadIds() {
      return new Set(unreadThreadIds);
    },
  };
}

export const appBadgeController: AppBadgeController = createAppBadgeController();
