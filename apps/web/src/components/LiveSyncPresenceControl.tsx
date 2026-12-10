// FILE: LiveSyncPresenceControl.tsx
// Purpose: Compact live multi-device presence pill + popover with per-device jump and explicit
//          Follow/Mirror mode toggle (default Off).
// Layer: Chat / route header control

import type { ThreadId } from "@saint/contracts";
import { useNavigate } from "@tanstack/react-router";
import { memo, useMemo, useState } from "react";

import { Badge } from "~/components/ui/badge";
import { Button } from "~/components/ui/button";
import { Popover, PopoverPopup, PopoverTrigger } from "~/components/ui/popover";
import { isElectron } from "~/env";
import { usePairedHostsStore } from "~/lib/pairedHostsStore";
import { cn } from "~/lib/utils";
import { usePwaInstallStore } from "~/pwa/pwaInstallStore";
import { useStore } from "~/store";
import { useUiSyncPresenceStore } from "~/uiSync/uiSyncPresenceStore";

export const LiveSyncPresenceControl = memo(function LiveSyncPresenceControl(props: {
  readonly activeThreadId?: ThreadId | string | null;
}) {
  const [popoverOpen, setPopoverOpen] = useState(false);
  const navigate = useNavigate();
  const selfClientId = useUiSyncPresenceStore((state) => state.selfClientId);
  const presences = useUiSyncPresenceStore((state) => state.presences);
  const followMode = useUiSyncPresenceStore((state) => state.followMode);
  const setFollowMode = useUiSyncPresenceStore((state) => state.setFollowMode);
  const threadShellById = useStore((state) => state.threadShellById);
  const openHostHub = usePairedHostsStore((state) => state.openHub);
  const savedHostCount = usePairedHostsStore((state) => state.hosts.length);
  const canPromptInstall = usePwaInstallStore((state) => state.canPromptInstall);
  const promptInstall = usePwaInstallStore((state) => state.promptInstall);

  const otherDevices = useMemo(
    () => presences.filter((entry) => entry.clientId !== selfClientId),
    [presences, selfClientId],
  );

  const typingHereDevice = useMemo(() => {
    if (!props.activeThreadId) return null;
    return otherDevices.find((entry) => entry.typingInThreadId === props.activeThreadId) ?? null;
  }, [otherDevices, props.activeThreadId]);

  if (isElectron && otherDevices.length === 0 && followMode === "off") {
    return null;
  }

  const isFollowing = followMode !== "off";
  const countLabel = typingHereDevice
    ? `${typingHereDevice.deviceType} typing…`
    : isFollowing
      ? "Following"
      : otherDevices.length > 0
        ? `${otherDevices.length + 1} live`
        : "Hosts";

  return (
    <Popover open={popoverOpen} onOpenChange={setPopoverOpen}>
      <PopoverTrigger
        render={
          <Button
            type="button"
            variant="ghost"
            size="xs"
            aria-label="Live connected devices and mirror sync"
            className={cn(
              "h-7 gap-1.5 rounded-full border px-2 text-ui-xs font-medium",
              isFollowing
                ? "border-emerald-500/45 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300"
                : "border-border/65 bg-muted/35 text-muted-foreground hover:text-foreground",
            )}
          />
        }
      >
        <span
          aria-hidden
          className={cn(
            "size-1.5 shrink-0 rounded-full bg-emerald-500",
            typingHereDevice || isFollowing ? "animate-pulse" : undefined,
          )}
        />
        <span className="max-w-28 truncate">{countLabel}</span>
      </PopoverTrigger>
      <PopoverPopup align="end" side="bottom" className="w-76 max-w-[calc(100vw-1.5rem)] p-3">
        <div className="space-y-3">
          <div className="flex items-center justify-between gap-2">
            <div>
              <div className="text-ui font-medium text-foreground">Live synced devices</div>
              <div className="text-ui-xs text-muted-foreground">
                Chats, folders, nested sessions &amp; drafts stay in sync across all devices.
              </div>
            </div>
          </div>

          <div className="space-y-1.5 rounded-lg border border-border/70 bg-muted/25 p-2">
            <div className="flex items-center justify-between gap-2">
              <span className="text-ui-sm font-medium text-foreground">Follow active chat</span>
              <div className="flex items-center gap-1">
                <Button
                  type="button"
                  size="xs"
                  variant={followMode === "off" ? "default" : "ghost"}
                  onClick={() => setFollowMode("off")}
                >
                  Off
                </Button>
                <Button
                  type="button"
                  size="xs"
                  variant={followMode === "any" ? "default" : "ghost"}
                  onClick={() => setFollowMode("any")}
                >
                  Follow any
                </Button>
              </div>
            </div>
            <p className="text-ui-xs text-muted-foreground">
              {followMode === "off"
                ? "Browse independently while still seeing all live updates."
                : followMode === "any"
                  ? "Automatically jumps to whichever thread another device opens."
                  : "Following the selected device's active thread."}
            </p>
          </div>

          <div className="space-y-1.5">
            {otherDevices.length === 0 ? (
              <div className="py-1 text-ui-xs text-muted-foreground">
                No other devices connected right now.
              </div>
            ) : (
              otherDevices.map((device) => {
                const threadTitle = device.activeThreadId
                  ? (threadShellById?.[device.activeThreadId as ThreadId]?.title ?? "Active thread")
                  : device.activeRoute;
                const isFollowed = followMode === device.clientId;
                return (
                  <div
                    key={device.clientId}
                    className="flex items-center justify-between gap-2 rounded-lg border border-border/60 bg-background/60 px-2.5 py-2"
                  >
                    <div className="min-w-0 flex-1">
                      <div className="flex items-center gap-1.5">
                        <span
                          aria-hidden
                          className="size-1.5 shrink-0 rounded-full bg-emerald-500"
                        />
                        <span className="truncate text-ui-sm font-medium text-foreground">
                          {device.deviceLabel}
                        </span>
                        {device.typingInThreadId ? (
                          <Badge variant="outline" size="sm">
                            Typing
                          </Badge>
                        ) : null}
                      </div>
                      <div className="truncate text-ui-xs text-muted-foreground">{threadTitle}</div>
                    </div>
                    <div className="flex shrink-0 items-center gap-1">
                      {device.activeThreadId && device.activeThreadId !== props.activeThreadId ? (
                        <Button
                          type="button"
                          size="xs"
                          variant="outline"
                          onClick={() => {
                            if (!device.activeThreadId) return;
                            setPopoverOpen(false);
                            void navigate({
                              to: "/$threadId",
                              params: { threadId: device.activeThreadId },
                            });
                          }}
                        >
                          Jump
                        </Button>
                      ) : null}
                      <Button
                        type="button"
                        size="xs"
                        variant={isFollowed ? "default" : "ghost"}
                        onClick={() => setFollowMode(isFollowed ? "off" : device.clientId)}
                      >
                        {isFollowed ? "Following" : "Follow"}
                      </Button>
                    </div>
                  </div>
                );
              })
            )}
          </div>
          {!isElectron ? (
            <div className="flex flex-wrap items-center justify-between gap-2 border-t border-border/60 pt-2.5">
              <Button
                type="button"
                size="xs"
                variant="outline"
                onClick={() => {
                  setPopoverOpen(false);
                  openHostHub();
                }}
              >
                Switch host{savedHostCount > 1 ? ` (${savedHostCount})` : ""}
              </Button>
              {canPromptInstall ? (
                <Button
                  type="button"
                  size="xs"
                  variant="ghost"
                  onClick={() => {
                    setPopoverOpen(false);
                    void promptInstall();
                  }}
                >
                  Install App
                </Button>
              ) : null}
            </div>
          ) : null}
        </div>
      </PopoverPopup>
    </Popover>
  );
});
