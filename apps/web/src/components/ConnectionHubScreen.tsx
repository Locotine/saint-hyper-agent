// FILE: ConnectionHubScreen.tsx
// Purpose: Multi-host Connection Hub & offline recovery overlay for web/PWA clients.
//          Lets one phone/tablet/PWA switch between multiple paired Tailscale/LAN host machines,
//          connect directly to a normal Saint web server (without QR), or install the PWA.
// Layer: Web shell overlay / dialog

import { useEffect, useState } from "react";

import { isElectron } from "~/env";
import {
  normalizeSaintHostInput,
  recordCurrentWebHostConnection,
  usePairedHostsStore,
  type SavedSaintHost,
} from "~/lib/pairedHostsStore";
import { usePwaInstallStore } from "~/pwa/pwaInstallStore";
import { useStore } from "~/store";
import { addWsTransportStateListener } from "~/wsTransportEvents";
import { Badge } from "~/components/ui/badge";
import { Button } from "~/components/ui/button";
import {
  Dialog,
  DialogDescription,
  DialogHeader,
  DialogPanel,
  DialogPopup,
  DialogTitle,
} from "~/components/ui/dialog";
import { Input } from "~/components/ui/input";
import { Spinner } from "~/components/ui/spinner";
import {
  ExternalLinkIcon,
  GlobeIcon,
  PlusIcon,
  RefreshCwIcon,
  ServerIcon,
  TrashCanIcon,
} from "~/lib/icons";
import { cn } from "~/lib/utils";

const OFFLINE_OVERLAY_DELAY_MS = 4_500;

function hostKindBadgeLabel(host: SavedSaintHost): string {
  if (host.kind === "tailscale") return host.isHttps ? "Tailscale HTTPS" : "Tailscale";
  if (host.kind === "lan") return "LAN";
  return "Direct Web";
}

function ConnectionHubBody(props: {
  readonly isDisconnected: boolean;
  readonly onClose?: () => void;
}) {
  const hosts = usePairedHostsStore((state) => state.hosts);
  const statusByUrl = usePairedHostsStore((state) => state.statusByUrl);
  const upsertHost = usePairedHostsStore((state) => state.upsertHost);
  const renameHost = usePairedHostsStore((state) => state.renameHost);
  const removeHost = usePairedHostsStore((state) => state.removeHost);
  const refreshStatuses = usePairedHostsStore((state) => state.refreshStatuses);

  const canPromptInstall = usePwaInstallStore((state) => state.canPromptInstall);
  const isStandalone = usePwaInstallStore((state) => state.isStandalone);
  const isIos = usePwaInstallStore((state) => state.isIos);
  const promptInstall = usePwaInstallStore((state) => state.promptInstall);

  const [newHostUrl, setNewHostUrl] = useState("");
  const [newHostName, setNewHostName] = useState("");
  const [inputError, setInputError] = useState<string | null>(null);
  const [editingUrl, setEditingUrl] = useState<string | null>(null);
  const [editingName, setEditingName] = useState("");

  const currentOrigin = typeof window !== "undefined" ? window.location.origin : "";

  useEffect(() => {
    void refreshStatuses();
  }, [refreshStatuses]);

  const handleConnectHost = (targetUrl: string) => {
    if (typeof window === "undefined") return;
    if (targetUrl === currentOrigin) {
      window.location.reload();
      return;
    }
    window.location.assign(targetUrl);
  };

  const handleAddAndConnect = () => {
    const normalized = normalizeSaintHostInput(newHostUrl);
    if (!normalized) {
      setInputError(
        "Enter a valid Tailscale URL (e.g. https://my-pc.ts.net or 100.x.x.x:3883), LAN IP, or direct Saint server URL.",
      );
      return;
    }
    setInputError(null);
    upsertHost({
      url: normalized.origin,
      name: newHostName.trim() || undefined,
    });
    setNewHostUrl("");
    setNewHostName("");
    window.location.assign(normalized.navigationUrl);
  };

  return (
    <div className="space-y-4">
      {props.isDisconnected ? (
        <div className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-amber-500/35 bg-amber-500/10 px-3.5 py-2.5">
          <div className="min-w-0 flex-1 space-y-0.5">
            <p className="text-ui-sm font-medium text-foreground">
              Cannot reach current Saint host
            </p>
            <p className="truncate font-mono text-ui-xs text-muted-foreground">{currentOrigin}</p>
          </div>
          <Button
            size="xs"
            variant="outline"
            onClick={() => {
              window.location.reload();
            }}
          >
            <RefreshCwIcon className="size-3.5" />
            Retry
          </Button>
        </div>
      ) : null}

      <div className="space-y-2">
        <div className="flex items-center justify-between gap-2">
          <span className="text-ui-sm font-medium text-foreground">
            Saved hosts ({hosts.length})
          </span>
          <Button
            size="xs"
            variant="ghost"
            onClick={() => void refreshStatuses()}
            className="text-muted-foreground"
          >
            <RefreshCwIcon className="size-3.5" />
            Check status
          </Button>
        </div>

        {hosts.length === 0 ? (
          <div className="rounded-xl border border-dashed border-border/70 px-4 py-5 text-center text-ui-sm text-muted-foreground">
            No saved hosts yet. Add a Tailscale/LAN host or a direct Saint web server URL below.
          </div>
        ) : (
          <div className="divide-y divide-border/60 overflow-hidden rounded-xl border border-border/70 bg-card/60">
            {hosts.map((host) => {
              const status = statusByUrl[host.url] ?? "unknown";
              const isCurrent = host.url === currentOrigin;
              const isEditing = editingUrl === host.url;
              return (
                <div
                  key={host.url}
                  className="flex flex-col gap-2 px-3.5 py-3 sm:flex-row sm:items-center sm:justify-between"
                >
                  <div className="min-w-0 flex-1 space-y-1">
                    {isEditing ? (
                      <div className="flex items-center gap-1.5">
                        <Input
                          size="sm"
                          value={editingName}
                          onChange={(event) => setEditingName(event.target.value)}
                          onKeyDown={(event) => {
                            if (event.key === "Enter") {
                              renameHost(host.url, editingName);
                              setEditingUrl(null);
                            } else if (event.key === "Escape") {
                              setEditingUrl(null);
                            }
                          }}
                          aria-label="Host display name"
                          className="max-w-xs"
                        />
                        <Button
                          size="xs"
                          onClick={() => {
                            renameHost(host.url, editingName);
                            setEditingUrl(null);
                          }}
                        >
                          Save
                        </Button>
                        <Button size="xs" variant="ghost" onClick={() => setEditingUrl(null)}>
                          Cancel
                        </Button>
                      </div>
                    ) : (
                      <div className="flex flex-wrap items-center gap-1.5">
                        <span
                          aria-label={status}
                          className={cn(
                            "inline-flex size-2 shrink-0 rounded-full",
                            status === "online"
                              ? "bg-emerald-500"
                              : status === "offline"
                                ? "bg-rose-500/80"
                                : "bg-muted-foreground/45",
                          )}
                        />
                        <span className="truncate text-ui font-medium text-foreground">
                          {host.name}
                        </span>
                        <Badge variant="outline" size="sm">
                          {hostKindBadgeLabel(host)}
                        </Badge>
                        {isCurrent ? (
                          <Badge variant="secondary" size="sm">
                            Current
                          </Badge>
                        ) : null}
                      </div>
                    )}
                    <div className="flex flex-wrap items-center gap-2 text-ui-xs text-muted-foreground">
                      <span className="truncate font-mono">{host.url}</span>
                      {status === "checking" ? (
                        <span className="inline-flex items-center gap-1">
                          <Spinner className="size-3" /> Checking…
                        </span>
                      ) : status === "online" ? (
                        <span className="text-emerald-600 dark:text-emerald-400">Online</span>
                      ) : status === "offline" ? (
                        <span>Offline</span>
                      ) : null}
                    </div>
                  </div>
                  <div className="flex shrink-0 flex-wrap items-center gap-1.5">
                    <Button
                      size="xs"
                      variant={isCurrent ? "outline" : "default"}
                      onClick={() => handleConnectHost(host.url)}
                    >
                      <ExternalLinkIcon className="size-3.5" />
                      {isCurrent ? "Reload" : "Connect"}
                    </Button>
                    {!isEditing ? (
                      <Button
                        size="xs"
                        variant="ghost"
                        onClick={() => {
                          setEditingUrl(host.url);
                          setEditingName(host.name);
                        }}
                      >
                        Rename
                      </Button>
                    ) : null}
                    {!isCurrent ? (
                      <Button
                        size="xs"
                        variant="ghost"
                        aria-label={`Remove ${host.name}`}
                        onClick={() => removeHost(host.url)}
                        className="text-muted-foreground hover:text-destructive"
                      >
                        <TrashCanIcon className="size-3.5" />
                      </Button>
                    ) : null}
                  </div>
                </div>
              );
            })}
          </div>
        )}
      </div>

      <div className="space-y-2 rounded-xl border border-border/70 bg-muted/20 p-3.5">
        <div className="flex items-center gap-1.5 text-ui-sm font-medium text-foreground">
          <PlusIcon className="size-3.5" />
          Connect to a Tailscale host or direct Saint server
        </div>
        <p className="text-ui-xs text-muted-foreground">
          Paste a Tailscale / LAN host URL, a QR pairing link, or any normal Saint web server URL
          (no QR needed for direct servers).
        </p>
        <div className="grid gap-2 sm:grid-cols-[1fr_auto]">
          <Input
            size="sm"
            value={newHostUrl}
            onChange={(event) => {
              setNewHostUrl(event.target.value);
              setInputError(null);
            }}
            onKeyDown={(event) => {
              if (event.key === "Enter") handleAddAndConnect();
            }}
            placeholder="https://my-pc.ts.net or 100.x.x.x:3883 or localhost:3773"
            aria-label="Host URL"
            spellCheck={false}
            autoCorrect="off"
            autoCapitalize="off"
          />
          <Button size="sm" onClick={handleAddAndConnect}>
            Connect
          </Button>
        </div>
        <Input
          size="sm"
          value={newHostName}
          onChange={(event) => setNewHostName(event.target.value)}
          placeholder="Optional nickname (e.g. Home PC, MacBook Pro)"
          aria-label="Optional host nickname"
        />
        {inputError ? <p className="text-ui-xs text-destructive">{inputError}</p> : null}
      </div>

      {!isStandalone ? (
        <div className="flex flex-col gap-2 rounded-xl border border-border/60 bg-background/60 px-3.5 py-3 sm:flex-row sm:items-center sm:justify-between">
          <div className="min-w-0 space-y-0.5">
            <div className="flex items-center gap-1.5 text-ui-sm font-medium text-foreground">
              <GlobeIcon className="size-3.5 text-muted-foreground" />
              Install Saint as an app (PWA)
            </div>
            <p className="text-ui-xs text-muted-foreground">
              {canPromptInstall
                ? "Install to your home screen for fullscreen chat and fast host switching."
                : isIos
                  ? "In Safari / Brave: tap Share → Add to Home Screen for fullscreen app mode."
                  : "Enable Tailscale HTTPS on Desktop Settings for one-tap PWA installation."}
            </p>
          </div>
          {canPromptInstall ? (
            <Button size="xs" variant="outline" onClick={() => void promptInstall()}>
              Install App
            </Button>
          ) : null}
        </div>
      ) : null}

      {props.onClose ? (
        <div className="flex justify-end">
          <Button size="sm" variant="ghost" onClick={props.onClose}>
            Close
          </Button>
        </div>
      ) : null}
    </div>
  );
}

export function ConnectionHubScreen() {
  const hubOpen = usePairedHostsStore((state) => state.hubOpen);
  const openHub = usePairedHostsStore((state) => state.openHub);
  const closeHub = usePairedHostsStore((state) => state.closeHub);
  const threadsHydrated = useStore((state) => state.threadsHydrated);

  const [transportDisconnected, setTransportDisconnected] = useState(false);
  const [showColdOfflineOverlay, setShowColdOfflineOverlay] = useState(false);

  useEffect(() => {
    if (isElectron || typeof window === "undefined") return;

    let offlineTimer: number | null = null;
    const clearOfflineTimer = () => {
      if (offlineTimer !== null) {
        window.clearTimeout(offlineTimer);
        offlineTimer = null;
      }
    };

    const unsub = addWsTransportStateListener(
      (state) => {
        if (state === "open") {
          clearOfflineTimer();
          setTransportDisconnected(false);
          setShowColdOfflineOverlay(false);
          recordCurrentWebHostConnection();
        } else if (state === "closed" || state === "connecting") {
          if (state === "closed") {
            setTransportDisconnected(true);
          }
          if (offlineTimer === null) {
            offlineTimer = window.setTimeout(() => {
              offlineTimer = null;
              if (!useStore.getState().threadsHydrated) {
                setShowColdOfflineOverlay(true);
              }
            }, OFFLINE_OVERLAY_DELAY_MS);
          }
        }
      },
      { replayCurrent: true },
    );

    const onOffline = () => {
      setTransportDisconnected(true);
      if (!useStore.getState().threadsHydrated) {
        setShowColdOfflineOverlay(true);
      }
    };
    window.addEventListener("offline", onOffline);

    return () => {
      clearOfflineTimer();
      unsub();
      window.removeEventListener("offline", onOffline);
    };
  }, []);

  // Once hydrated, dismiss the cold-boot offline overlay automatically.
  useEffect(() => {
    if (threadsHydrated && showColdOfflineOverlay) {
      setShowColdOfflineOverlay(false);
    }
  }, [showColdOfflineOverlay, threadsHydrated]);

  if (isElectron) return null;

  return (
    <>
      {/* Full-screen Connection Hub when booting offline / host asleep so the user can switch hosts */}
      {showColdOfflineOverlay && !hubOpen ? (
        <div
          role="dialog"
          aria-modal="true"
          aria-label="Saint host connections"
          className="fixed inset-0 z-50 flex items-center justify-center overflow-y-auto bg-background/95 pt-[calc(1rem+var(--app-safe-area-top))] pr-[calc(1rem+var(--app-safe-area-right))] pb-[calc(1rem+var(--app-safe-area-bottom))] pl-[calc(1rem+var(--app-safe-area-left))] backdrop-blur-sm"
        >
          <div className="w-full max-w-lg rounded-2xl border border-border bg-card p-5 shadow-xl">
            <div className="mb-4 flex items-center gap-2.5">
              <ServerIcon className="size-5 text-muted-foreground" />
              <div>
                <h1 className="text-ui-lg font-semibold text-foreground">Saint Connections</h1>
                <p className="text-ui-xs text-muted-foreground">
                  Pick a paired Tailscale / LAN host or connect to any Saint web server.
                </p>
              </div>
            </div>
            <ConnectionHubBody isDisconnected={true} />
          </div>
        </div>
      ) : null}

      {/* Non-blocking pill when an already-loaded session temporarily loses connection */}
      {transportDisconnected && threadsHydrated && !hubOpen ? (
        <div className="pointer-events-none fixed inset-x-0 bottom-3 z-40 flex justify-center px-3 pb-[var(--app-safe-area-bottom)]">
          <div className="pointer-events-auto flex items-center gap-2.5 rounded-full border border-border/80 bg-popover/95 px-3.5 py-1.5 text-ui-xs text-foreground shadow-lg backdrop-blur">
            <Spinner className="size-3.5" />
            <span>Reconnecting to host…</span>
            <Button
              size="xs"
              variant="outline"
              className="h-6 rounded-full px-2.5"
              onClick={openHub}
            >
              Switch host
            </Button>
          </div>
        </div>
      ) : null}

      {/* On-demand Multi-Host Connection Hub dialog */}
      <Dialog open={hubOpen} onOpenChange={(open) => (open ? openHub() : closeHub())}>
        <DialogPopup className="max-w-xl">
          <DialogHeader className="px-5 pt-5">
            <DialogTitle>Saint Host Connections</DialogTitle>
            <DialogDescription>
              Switch between paired Tailscale / LAN host machines or connect directly to a normal
              Saint web server.
            </DialogDescription>
          </DialogHeader>
          <DialogPanel className="px-5 pb-5">
            <ConnectionHubBody isDisconnected={transportDisconnected} onClose={closeHub} />
          </DialogPanel>
        </DialogPopup>
      </Dialog>
    </>
  );
}
