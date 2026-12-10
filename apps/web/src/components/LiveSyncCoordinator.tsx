// FILE: LiveSyncCoordinator.tsx
// Purpose: Starts the N-device UI sync coordinator, publishes active route/thread presence,
//          and drives optional Follow/Mirror navigation when enabled by the user.
// Layer: App shell coordinator

import { useLocation, useNavigate, useParams } from "@tanstack/react-router";
import { useEffect, useRef } from "react";

import { ConnectionHubScreen } from "~/components/ConnectionHubScreen";
import { initPwaSupport } from "~/pwa/pwaInstallStore";
import { startUiSyncCoordinator } from "~/uiSync/uiSyncCoordinator";
import { useUiSyncPresenceStore } from "~/uiSync/uiSyncPresenceStore";

export function LiveSyncCoordinator() {
  const navigate = useNavigate();
  const pathname = useLocation({ select: (location) => location.pathname });
  const routeThreadId = useParams({
    strict: false,
    select: (params) => (typeof params.threadId === "string" ? params.threadId : null),
  });
  const selfClientId = useUiSyncPresenceStore((state) => state.selfClientId);
  const presences = useUiSyncPresenceStore((state) => state.presences);
  const followMode = useUiSyncPresenceStore((state) => state.followMode);
  const controllerRef = useRef<ReturnType<typeof startUiSyncCoordinator> | null>(null);
  const lastFollowedKeyRef = useRef<string | null>(null);

  useEffect(() => {
    initPwaSupport();
    const controller = startUiSyncCoordinator();
    controllerRef.current = controller;
    return () => {
      controllerRef.current = null;
      controller.stop();
    };
  }, []);

  useEffect(() => {
    controllerRef.current?.publishRoutePresence({
      activeRoute: pathname,
      activeThreadId: routeThreadId,
    });
  }, [pathname, routeThreadId]);

  // Follow / Mirror mode (default OFF): when explicitly enabled, jump to the thread that the
  // followed device (or any other active device) most recently switched to.
  useEffect(() => {
    if (followMode === "off") {
      lastFollowedKeyRef.current = null;
      return;
    }
    const candidates = presences.filter(
      (entry) =>
        entry.clientId !== selfClientId &&
        entry.activeThreadId !== null &&
        (followMode === "any" || entry.clientId === followMode),
    );
    if (candidates.length === 0) return;
    candidates.sort((a, b) => b.updatedAt.localeCompare(a.updatedAt));
    const latest = candidates[0]!;
    if (!latest.activeThreadId) return;

    const followKey = `${latest.clientId}:${latest.activeThreadId}:${latest.updatedAt}`;
    if (lastFollowedKeyRef.current === followKey) return;
    lastFollowedKeyRef.current = followKey;

    if (latest.activeThreadId === routeThreadId) return;
    void navigate({
      to: "/$threadId",
      params: { threadId: latest.activeThreadId },
    });
  }, [followMode, navigate, presences, routeThreadId, selfClientId]);

  return <ConnectionHubScreen />;
}
