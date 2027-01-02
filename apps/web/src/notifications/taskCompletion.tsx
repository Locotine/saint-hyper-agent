// FILE: taskCompletion.tsx
// Purpose: Bridges thread completion and attention-needed events to in-app toasts and OS notifications.
// Layer: Notification runtime
// Exports: TaskCompletionNotifications and browser permission helpers

import { ThreadId } from "@saint/contracts";
import { LOCAL_HOST_ID, scopeThread, type HostId } from "@saint/shared/hostId";
import { useNavigate, useParams } from "@tanstack/react-router";
import { useMemo, useEffect, useRef, useState } from "react";
import { toastManager } from "../components/ui/toast";
import { resolveVisibleToastThreadIds } from "../components/ui/toastRouteVisibility";
import { useAppSettings, type AppSettings } from "../appSettings";
import { HostScope } from "../hosts/hostScope";
import { useRemoteHostIds } from "../hosts/hostStores";
import { isElectron } from "../env";
import { useDiffRouteSearch } from "../hooks/useDiffRouteSearch";
import { selectSplitView, useSplitViewStore } from "../splitViewStore";
import { selectRightDockState, useRightDockStore } from "../rightDockStore";
import { useStore } from "../store";
import {
  collectSnoozedThreadIds,
  createNotificationThreadsSelector,
  createSidebarThreadSummariesSelector,
} from "../storeSelectors";
import { useTerminalStateStore } from "../terminalStateStore";
import type { Thread } from "../types";
import {
  buildTerminalAttentionCopy,
  buildTerminalCompletionCopy,
  buildInputNeededCopy,
  buildTaskCompletionCopy,
  collectCompletedThreadCandidates,
  completedThreadNotificationKey,
  collectCompletedTerminalCandidates,
  collectInputNeededThreadCandidates,
  collectTerminalAttentionCandidates,
  collectSnoozeReminderCandidates,
  isNotificationRuntimeFreshTimestamp,
  shouldAttemptSystemTaskNotification,
  shouldShowThreadNotificationToast,
} from "./taskCompletion.logic";
import { claimSnoozeReminder } from "./snoozeReminderReceipts";
import { appBadgeController } from "./appBadge";
import { serverNowMs } from "../lib/serverClock";

export type BrowserNotificationPermissionState =
  | NotificationPermission
  | "unsupported"
  | "insecure";

function isBrowserNotificationSupported(): boolean {
  return typeof window !== "undefined" && "Notification" in window;
}

// Browsers require secure contexts and a user gesture before asking for permission.
export function readBrowserNotificationPermissionState(): BrowserNotificationPermissionState {
  if (typeof window === "undefined") {
    return "unsupported";
  }
  if (!isBrowserNotificationSupported()) {
    return "unsupported";
  }
  if (!window.isSecureContext) {
    return "insecure";
  }
  return Notification.permission;
}

export async function requestBrowserNotificationPermission(): Promise<BrowserNotificationPermissionState> {
  const current = readBrowserNotificationPermissionState();
  if (current === "unsupported" || current === "insecure" || current === "denied") {
    return current;
  }
  if (current === "granted") {
    return current;
  }
  return Notification.requestPermission();
}

function isWindowForeground(): boolean {
  if (typeof document === "undefined") {
    return true;
  }
  return document.visibilityState === "visible" && document.hasFocus();
}

interface ThreadNotificationCopy {
  title: string;
  body: string;
}

// Notification opens are generic thread activations, so they clear splitViewId
// instead of resurrecting a hidden split pairing.
function focusThread(threadId: Thread["id"], navigate: ReturnType<typeof useNavigate>): void {
  appBadgeController.clearThreads([threadId]);
  void navigate({
    to: "/$threadId",
    params: { threadId },
    search: (previous) => ({ ...previous, splitViewId: undefined }),
  });
}

async function showSystemThreadNotification(
  copy: ThreadNotificationCopy,
  threadId: Thread["id"],
  navigate: ReturnType<typeof useNavigate>,
): Promise<boolean> {
  const { body, title } = copy;

  if (window.desktopBridge) {
    const supported = await window.desktopBridge.notifications.isSupported();
    if (!supported) {
      return false;
    }
    return window.desktopBridge.notifications.show({
      title,
      body,
      silent: false,
      suppressWhenForeground: true,
      threadId,
    });
  }

  if (readBrowserNotificationPermissionState() !== "granted") {
    return false;
  }

  const notification = new Notification(title, {
    body,
    tag: `thread-notification:${threadId}`,
  });
  notification.addEventListener("click", () => {
    window.focus();
    focusThread(threadId, navigate);
  });
  return true;
}

function showThreadToast(
  copy: ThreadNotificationCopy,
  threadId: Thread["id"],
  tone: "success" | "warning",
  navigate: ReturnType<typeof useNavigate>,
): void {
  const { body, title } = copy;
  toastManager.add({
    type: tone,
    title,
    description: body,
    data: {
      allowCrossThreadVisibility: true,
      compactContextual: true,
      threadId,
      dismissAfterVisibleMs: 8000,
    },
    actionProps: {
      "aria-label": `Open ${title}`,
      children: "Open",
      onClick: () => focusThread(threadId, navigate),
    },
  });
}

interface LocalTerminalCompletionNotificationsProps {
  readonly threadsHydrated: boolean;
  readonly snoozedThreadIds: ReadonlySet<ThreadId>;
  readonly visibleThreadIds: ReadonlySet<ThreadId>;
  readonly enableTaskCompletionToasts: boolean;
  readonly enableSystemTaskCompletionNotifications: boolean;
  readonly navigate: ReturnType<typeof useNavigate>;
}

/** Local-only terminal subscriber so remote host notification runtimes never re-render on local terminal updates. */
function LocalTerminalCompletionNotifications({
  threadsHydrated,
  snoozedThreadIds,
  visibleThreadIds,
  enableTaskCompletionToasts,
  enableSystemTaskCompletionNotifications,
  navigate,
}: LocalTerminalCompletionNotificationsProps) {
  const terminalStateByThreadId = useTerminalStateStore((store) => store.terminalStateByThreadId);
  const previousTerminalStateRef = useRef(terminalStateByThreadId);
  const readyRef = useRef(false);

  useEffect(() => {
    if (!threadsHydrated) {
      return;
    }

    if (!readyRef.current) {
      previousTerminalStateRef.current = terminalStateByThreadId;
      readyRef.current = true;
      return;
    }

    if (previousTerminalStateRef.current === terminalStateByThreadId) {
      return;
    }

    const terminalCompletions = collectCompletedTerminalCandidates(
      previousTerminalStateRef.current,
      terminalStateByThreadId,
    ).filter((candidate) => !snoozedThreadIds.has(candidate.threadId));
    const terminalAttentionCandidates = collectTerminalAttentionCandidates(
      previousTerminalStateRef.current,
      terminalStateByThreadId,
    ).filter((candidate) => !snoozedThreadIds.has(candidate.threadId));
    previousTerminalStateRef.current = terminalStateByThreadId;

    if (terminalCompletions.length === 0 && terminalAttentionCandidates.length === 0) {
      return;
    }

    const windowForeground = isWindowForeground();
    const shouldAttemptSystemNotification = shouldAttemptSystemTaskNotification({
      enabled: enableSystemTaskCompletionNotifications,
      isWindowForeground: windowForeground,
    });

    for (const completion of terminalCompletions) {
      const copy = buildTerminalCompletionCopy(completion);
      if (
        enableSystemTaskCompletionNotifications &&
        (!windowForeground || !visibleThreadIds.has(completion.threadId))
      ) {
        appBadgeController.markUnread(completion.threadId);
      }
      if (
        enableTaskCompletionToasts &&
        shouldShowThreadNotificationToast({
          threadId: completion.threadId,
          visibleThreadIds,
        })
      ) {
        showThreadToast(copy, completion.threadId, "success", navigate);
      }

      if (shouldAttemptSystemNotification) {
        void showSystemThreadNotification(copy, completion.threadId, navigate);
      }
    }

    for (const candidate of terminalAttentionCandidates) {
      const copy = buildTerminalAttentionCopy(candidate);
      if (
        enableSystemTaskCompletionNotifications &&
        (!windowForeground || !visibleThreadIds.has(candidate.threadId))
      ) {
        appBadgeController.markUnread(candidate.threadId);
      }
      if (
        enableTaskCompletionToasts &&
        shouldShowThreadNotificationToast({
          threadId: candidate.threadId,
          visibleThreadIds,
        })
      ) {
        showThreadToast(copy, candidate.threadId, "warning", navigate);
      }

      if (shouldAttemptSystemNotification) {
        void showSystemThreadNotification(copy, candidate.threadId, navigate);
      }
    }
  }, [
    enableSystemTaskCompletionNotifications,
    enableTaskCompletionToasts,
    navigate,
    snoozedThreadIds,
    terminalStateByThreadId,
    threadsHydrated,
    visibleThreadIds,
  ]);

  return null;
}

/** The route id that opens a host's thread: bare for this computer, host-qualified otherwise. */
function hostThreadRouteId(hostId: HostId, threadId: Thread["id"]): Thread["id"] {
  return hostId === LOCAL_HOST_ID
    ? threadId
    : (scopeThread(hostId, threadId) as string as Thread["id"]);
}

/**
 * One runtime per host: this computer's at the root, and (multi-host) one per connected host
 * inside its `HostScope`, where `useStore` reads that host's store. A host's chats open by
 * their host-qualified route id; terminals, snooze reminders and the desktop menu action
 * stay with this computer's runtime.
 */
export function TaskCompletionNotifications(props: { hostId?: HostId } = {}) {
  const hostId = props.hostId ?? LOCAL_HOST_ID;
  const isLocal = hostId === LOCAL_HOST_ID;
  const { settings } = useAppSettings();
  const navigate = useNavigate();
  const activeThreadId = useParams({
    strict: false,
    select: (params) =>
      typeof params.threadId === "string" ? ThreadId.makeUnsafe(params.threadId) : null,
  });
  const routeSearch = useDiffRouteSearch();
  const splitView = useSplitViewStore(
    useMemo(() => selectSplitView(routeSearch.splitViewId ?? null), [routeSearch.splitViewId]),
  );
  const rightDockState = useRightDockStore(
    useMemo(() => selectRightDockState(activeThreadId), [activeThreadId]),
  );
  const [sidebarSummariesSelector] = useState(() => createSidebarThreadSummariesSelector());
  const sidebarSummaries = useStore(sidebarSummariesSelector);
  const snoozedThreadIds = useMemo(
    () => collectSnoozedThreadIds(sidebarSummaries),
    [sidebarSummaries],
  );
  const threadsHydrated = useStore((store) => store.threadsHydrated);
  const visibleThreadIdsKey = useMemo(
    () =>
      [
        ...resolveVisibleToastThreadIds({
          activeThreadId,
          splitView,
          rightDockRendered: routeSearch.view !== "editor",
          rightDockState,
        }),
      ]
        .toSorted()
        .join("\0"),
    [activeThreadId, rightDockState, routeSearch.view, splitView],
  );
  const visibleThreadIds = useMemo<ReadonlySet<ThreadId>>(
    () => new Set(visibleThreadIdsKey ? (visibleThreadIdsKey.split("\0") as ThreadId[]) : []),
    [visibleThreadIdsKey],
  );
  const notifiedSnoozeKeysRef = useRef(new Set<string>());

  useEffect(() => {
    if (!isLocal) {
      return;
    }
    appBadgeController.setEnabled(settings.enableSystemTaskCompletionNotifications);
  }, [isLocal, settings.enableSystemTaskCompletionNotifications]);

  useEffect(() => {
    if (!isLocal) {
      return;
    }
    const clearVisibleIfForeground = () => {
      if (isWindowForeground()) {
        appBadgeController.clearThreads(visibleThreadIds);
      }
    };
    clearVisibleIfForeground();
    window.addEventListener("focus", clearVisibleIfForeground);
    document.addEventListener("visibilitychange", clearVisibleIfForeground);
    return () => {
      window.removeEventListener("focus", clearVisibleIfForeground);
      document.removeEventListener("visibilitychange", clearVisibleIfForeground);
    };
  }, [isLocal, visibleThreadIds]);

  useEffect(() => {
    const onMenuAction = window.desktopBridge?.onMenuAction;
    if (!isLocal || typeof onMenuAction !== "function") {
      return;
    }

    const unsubscribe = onMenuAction((action) => {
      const prefix = "notification-open-thread:";
      if (!action.startsWith(prefix)) {
        return;
      }
      const threadId = action.slice(prefix.length).trim();
      if (threadId.length === 0) {
        return;
      }
      focusThread(threadId as Thread["id"], navigate);
    });

    return () => {
      unsubscribe?.();
    };
  }, [isLocal, navigate]);

  useEffect(() => {
    if (!threadsHydrated || !isLocal) return;
    // Parent ToastProvider subscribes in its passive effect, after this child.
    // Deliver after those effects so hydration cannot consume a lost toast.
    let cancelled = false;
    queueMicrotask(() => {
      if (cancelled) return;
      let storage: Storage | undefined;
      try {
        storage = window.localStorage;
      } catch {
        // In-memory receipts keep this runtime usable with storage blocked.
      }
      const systemEnabled = shouldAttemptSystemTaskNotification({
        enabled: settings.enableSystemTaskCompletionNotifications,
        isWindowForeground: isWindowForeground(),
      });
      for (const reminder of collectSnoozeReminderCandidates(sidebarSummaries)) {
        const key = `${reminder.threadId}:${reminder.reminderAt}`;
        if (notifiedSnoozeKeysRef.current.has(key)) continue;
        notifiedSnoozeKeysRef.current.add(key);
        if (!claimSnoozeReminder(reminder.threadId, reminder.reminderAt, storage)) continue;
        const copy = {
          title: reminder.title.trim() || "Untitled thread",
          body: "Ready to pick this thread back up.",
        };
        if (settings.enableTaskCompletionToasts) {
          showThreadToast(copy, reminder.threadId, "success", navigate);
        }
        if (systemEnabled) {
          void showSystemThreadNotification(copy, reminder.threadId, navigate);
        }
      }
    });
    return () => {
      cancelled = true;
    };
  }, [
    isLocal,
    navigate,
    settings.enableSystemTaskCompletionNotifications,
    settings.enableTaskCompletionToasts,
    sidebarSummaries,
    threadsHydrated,
  ]);

  return (
    <>
      <ThreadNotifications
        hostId={hostId}
        settings={settings}
        threadsHydrated={threadsHydrated}
        snoozedThreadIds={snoozedThreadIds}
        visibleThreadIds={visibleThreadIds}
        navigate={navigate}
      />
      {isLocal ? (
        <LocalTerminalCompletionNotifications
          threadsHydrated={threadsHydrated}
          snoozedThreadIds={snoozedThreadIds}
          visibleThreadIds={visibleThreadIds}
          enableTaskCompletionToasts={settings.enableTaskCompletionToasts}
          enableSystemTaskCompletionNotifications={settings.enableSystemTaskCompletionNotifications}
          navigate={navigate}
        />
      ) : null}
    </>
  );
}

/**
 * The only subscriber to full threads, per host. V8 keeps one scope for every callback a render
 * creates, so sharing a component with the reminder callbacks would let a reminder that never
 * changes hold the transcripts it was created beside long after they were evicted.
 */
function ThreadNotifications({
  hostId,
  settings,
  threadsHydrated,
  snoozedThreadIds,
  visibleThreadIds,
  navigate,
}: {
  readonly hostId: HostId;
  readonly settings: AppSettings;
  readonly threadsHydrated: boolean;
  readonly snoozedThreadIds: ReadonlySet<ThreadId>;
  readonly visibleThreadIds: ReadonlySet<ThreadId>;
  readonly navigate: ReturnType<typeof useNavigate>;
}) {
  const [notificationThreadsSelector] = useState(() => createNotificationThreadsSelector());
  const threads = useStore(notificationThreadsSelector);
  const previousThreadsRef = useRef<readonly Thread[]>([]);
  // Lazy state init: evaluated once, keeping the impure serverNowMs() call out
  // of re-renders (useRef(serverNowMs()) re-evaluates its argument every render).
  const [runtimeStartedAtMs] = useState(() => serverNowMs());
  const readyRef = useRef(false);
  const notifiedCompletionKeysRef = useRef(new Set<string>());

  useEffect(() => {
    if (!threadsHydrated) {
      return;
    }

    if (!readyRef.current) {
      previousThreadsRef.current = threads;
      readyRef.current = true;
      return;
    }

    if (previousThreadsRef.current === threads) {
      return;
    }

    const completions = collectCompletedThreadCandidates(previousThreadsRef.current, threads, {
      waitForSubagents: settings.notifyAfterSubagentsFinish,
    }).filter(
      (candidate) =>
        isNotificationRuntimeFreshTimestamp(candidate.completedAt, runtimeStartedAtMs) &&
        !snoozedThreadIds.has(candidate.threadId) &&
        !notifiedCompletionKeysRef.current.has(completedThreadNotificationKey(candidate)),
    );
    const inputNeededCandidates = collectInputNeededThreadCandidates(
      previousThreadsRef.current,
      threads,
    ).filter(
      (candidate) =>
        isNotificationRuntimeFreshTimestamp(candidate.createdAt, runtimeStartedAtMs) &&
        !snoozedThreadIds.has(candidate.threadId),
    );
    previousThreadsRef.current = threads;

    if (completions.length === 0 && inputNeededCandidates.length === 0) {
      return;
    }

    const windowForeground = isWindowForeground();
    const shouldAttemptSystemNotification = shouldAttemptSystemTaskNotification({
      enabled: settings.enableSystemTaskCompletionNotifications,
      isWindowForeground: windowForeground,
    });

    for (const completion of completions) {
      notifiedCompletionKeysRef.current.add(completedThreadNotificationKey(completion));
      const copy = buildTaskCompletionCopy(completion);
      const routeThreadId = hostThreadRouteId(hostId, completion.threadId);
      if (
        settings.enableSystemTaskCompletionNotifications &&
        (!windowForeground || !visibleThreadIds.has(routeThreadId))
      ) {
        appBadgeController.markUnread(routeThreadId);
      }
      if (
        settings.enableTaskCompletionToasts &&
        shouldShowThreadNotificationToast({
          threadId: routeThreadId,
          visibleThreadIds,
        })
      ) {
        showThreadToast(copy, routeThreadId, "success", navigate);
      }

      if (shouldAttemptSystemNotification) {
        void showSystemThreadNotification(copy, routeThreadId, navigate);
      }
    }

    for (const candidate of inputNeededCandidates) {
      const copy = buildInputNeededCopy(candidate);
      const routeThreadId = hostThreadRouteId(hostId, candidate.threadId);
      if (
        settings.enableSystemTaskCompletionNotifications &&
        (!windowForeground || !visibleThreadIds.has(routeThreadId))
      ) {
        appBadgeController.markUnread(routeThreadId);
      }
      if (
        settings.enableTaskCompletionToasts &&
        shouldShowThreadNotificationToast({
          threadId: routeThreadId,
          visibleThreadIds,
        })
      ) {
        showThreadToast(copy, routeThreadId, "warning", navigate);
      }

      if (shouldAttemptSystemNotification) {
        void showSystemThreadNotification(copy, routeThreadId, navigate);
      }
    }
  }, [
    hostId,
    navigate,
    settings.enableSystemTaskCompletionNotifications,
    settings.enableTaskCompletionToasts,
    settings.notifyAfterSubagentsFinish,
    snoozedThreadIds,
    threads,
    threadsHydrated,
    visibleThreadIds,
  ]);

  return null;
}

/** Multi-host: a notification runtime per connected host, reading that host's store. */
export function RemoteHostTaskCompletionNotifications() {
  return useRemoteHostIds().map((hostId) => (
    <HostScope key={hostId} hostId={hostId}>
      <TaskCompletionNotifications hostId={hostId} />
    </HostScope>
  ));
}

export function buildNotificationSettingsSupportText(
  permissionState: BrowserNotificationPermissionState,
): string {
  if (isElectron) {
    return "Desktop app notifications use your operating system notification center.";
  }
  switch (permissionState) {
    case "granted":
      return "Browser notifications are enabled for this app.";
    case "denied":
      return "Browser notifications are blocked. Re-enable them in your browser site settings.";
    case "insecure":
      return "Browser notifications need a secure context. Localhost works; plain HTTP does not.";
    case "unsupported":
      return "This browser does not support desktop notifications.";
    case "default":
      return "Allow browser notifications to get alerts when chats or terminal agents finish or need input in the background.";
  }
}
