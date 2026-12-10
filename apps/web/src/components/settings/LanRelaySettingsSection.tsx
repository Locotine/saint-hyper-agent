// FILE: LanRelaySettingsSection.tsx
// Purpose: Mobile LAN & Tailscale Relay controls with persistent QR pairing, paired device list
//          (online status, rename, revocation), and remote-client self-unpair status.
// Layer: Settings UI components
// Exports: LanRelaySettingsSection

import type { DesktopLanRelayClientSession, DesktopLanRelayState } from "@saint/contracts";
import { memo, useEffect, useMemo, useRef, useState } from "react";

import { Badge } from "~/components/ui/badge";
import { Button } from "~/components/ui/button";
import { Input } from "~/components/ui/input";
import { SelectItem } from "~/components/ui/select";
import { Spinner } from "~/components/ui/spinner";
import { Switch } from "~/components/ui/switch";
import { toastManager } from "~/components/ui/toast";
import { copyTextToClipboard } from "~/hooks/useCopyToClipboard";
import { isLanRelayRemoteSshAvailable } from "~/lib/lanRelayRemoteSshBridge";
import { usePairedHostsStore } from "~/lib/pairedHostsStore";
import { formatRelativeTime } from "~/lib/relativeTime";
import { cn } from "~/lib/utils";
import { usePwaInstallStore } from "~/pwa/pwaInstallStore";
import { SettingsSelectControl } from "./SettingControls";
import { SettingsListRow, SettingsRow, SettingsSection } from "./SettingsPanelPrimitives";

function lanRelayBridge() {
  return typeof window === "undefined" ? undefined : window.desktopBridge?.lanRelay;
}

interface RemotePairedSessionSummary {
  readonly hostName: string;
  readonly port: number;
  readonly session: DesktopLanRelayClientSession | null;
}

function formatPairedDateTime(iso: string): string {
  const parsed = new Date(iso);
  if (Number.isNaN(parsed.getTime())) return iso;
  return parsed.toLocaleString(undefined, {
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  });
}

function RemoteClientLanRelaySection(props: { readonly active: boolean }) {
  const [summary, setSummary] = useState<RemotePairedSessionSummary | null>(null);
  const [unpairing, setUnpairing] = useState(false);
  const openHostHub = usePairedHostsStore((state) => state.openHub);
  const savedHostCount = usePairedHostsStore((state) => state.hosts.length);
  const canPromptInstall = usePwaInstallStore((state) => state.canPromptInstall);
  const isStandalone = usePwaInstallStore((state) => state.isStandalone);
  const isIos = usePwaInstallStore((state) => state.isIos);
  const promptInstall = usePwaInstallStore((state) => state.promptInstall);

  useEffect(() => {
    if (!props.active || !isLanRelayRemoteSshAvailable()) return;
    let cancelled = false;
    void fetch("/api/lan-relay/session", {
      method: "GET",
      credentials: "same-origin",
      headers: { Accept: "application/json" },
    })
      .then((res) => (res.ok ? (res.json() as Promise<RemotePairedSessionSummary>) : null))
      .then((data) => {
        if (!cancelled && data) setSummary(data);
      })
      .catch(() => undefined);
    return () => {
      cancelled = true;
    };
  }, [props.active]);

  if (!props.active) return null;

  const session = summary?.session ?? null;
  const displayName = session ? session.customName?.trim() || session.label : null;

  const handleUnpairSelf = async () => {
    if (unpairing) return;
    setUnpairing(true);
    try {
      const response = await fetch("/api/lan-relay/logout", {
        method: "POST",
        credentials: "same-origin",
        headers: { Accept: "application/json" },
      });
      if (!response.ok) {
        throw new Error(`Unpair request failed (${response.status}).`);
      }
      window.location.replace("/pair");
    } catch (error) {
      setUnpairing(false);
      toastManager.add({
        type: "error",
        title: "Could not unpair this device",
        description: error instanceof Error ? error.message : String(error),
      });
    }
  };

  return (
    <SettingsSection title="Mobile, PWA & Host connections">
      {session && summary && displayName ? (
        <SettingsListRow
          align="start"
          title={
            <div className="flex flex-wrap items-center gap-2">
              <span
                className="inline-flex size-2 shrink-0 rounded-full bg-emerald-500"
                aria-hidden
              />
              <span className="font-medium text-foreground">{displayName}</span>
              <Badge variant="outline" size="sm">
                {session.pairedVia === "qr" ? "QR" : "Code"}
              </Badge>
              {session.isPwa ? (
                <Badge variant="outline" size="sm">
                  PWA
                </Badge>
              ) : null}
            </div>
          }
          description={`Connected to ${summary.hostName} · Paired ${formatPairedDateTime(session.createdAt)}`}
          actions={
            <Button
              size="xs"
              variant="destructive-outline"
              disabled={unpairing}
              onClick={() => void handleUnpairSelf()}
            >
              {unpairing ? "Unpairing…" : "Unpair this device"}
            </Button>
          }
        />
      ) : null}

      <SettingsRow
        title="Connected Saint hosts"
        description="Switch between multiple paired Tailscale / LAN host machines or connect directly to a normal Saint web server without QR pairing."
        status={
          savedHostCount > 0
            ? `${savedHostCount} saved ${savedHostCount === 1 ? "host" : "hosts"} on this device`
            : undefined
        }
        control={
          <Button size="xs" variant="outline" onClick={openHostHub}>
            Manage &amp; switch hosts
          </Button>
        }
      />

      {!isStandalone ? (
        <SettingsRow
          title="Install Saint App (PWA)"
          description={
            canPromptInstall
              ? "Add Saint to your home screen for fullscreen chat and one-tap host switching."
              : isIos
                ? "In iOS Safari / Brave, tap Share → Add to Home Screen for fullscreen app mode."
                : "Enable Tailscale HTTPS in Saint Desktop Settings to unlock full PWA installation and offline host switching."
          }
          control={
            canPromptInstall ? (
              <Button size="xs" variant="outline" onClick={() => void promptInstall()}>
                Install App
              </Button>
            ) : undefined
          }
        />
      ) : null}
    </SettingsSection>
  );
}

export const LanRelaySettingsSection = memo(function LanRelaySettingsSection(props: {
  readonly active: boolean;
}) {
  const [state, setState] = useState<DesktopLanRelayState | null>(null);
  const [busy, setBusy] = useState(false);
  const [editingSessionId, setEditingSessionId] = useState<string | null>(null);
  const [editingName, setEditingName] = useState("");
  const lastStateKeyRef = useRef<string | null>(null);

  const applyRelayState = (next: DesktopLanRelayState) => {
    const nextKey = JSON.stringify(next);
    if (lastStateKeyRef.current === nextKey) return;
    lastStateKeyRef.current = nextKey;
    setState(next);
  };

  useEffect(() => {
    const bridge = lanRelayBridge();
    if (!props.active || !bridge) return;
    let disposed = false;
    const unsubscribe = bridge.onState((nextState) => {
      if (!disposed) applyRelayState(nextState);
    });
    void bridge
      .getState()
      .then((initial) => {
        if (!disposed) applyRelayState(initial);
      })
      .catch(() => undefined);
    return () => {
      disposed = true;
      unsubscribe();
    };
  }, [props.active]);

  const primaryQrSvg =
    state?.tailscaleHttpsEnabled && state.httpsQrSvg ? state.httpsQrSvg : (state?.qrSvg ?? null);
  const qrDataUrl = useMemo(
    () => (primaryQrSvg ? `data:image/svg+xml;utf8,${encodeURIComponent(primaryQrSvg)}` : null),
    [primaryQrSvg],
  );
  const primaryPairingUrl =
    state?.tailscaleHttpsEnabled && state.httpsPairingUrl
      ? state.httpsPairingUrl
      : (state?.pairingUrl ?? null);

  const bridge = lanRelayBridge();
  if (!props.active) return null;
  if (!bridge) {
    return <RemoteClientLanRelaySection active={props.active} />;
  }
  if (!state) return null;

  const effectiveEnabled = Boolean(state.desiredEnabled ?? state.enabled);
  const isWaitingForInterface = Boolean(state.waitingForInterface);
  const tailscaleHttpsEnabled = Boolean(state.tailscaleHttpsEnabled);

  const handleToggleEnabled = async (
    enabled: boolean,
    bindAddress?: string,
    tailscaleHttps?: boolean,
  ) => {
    setBusy(true);
    try {
      const next = await bridge.setEnabled({
        enabled,
        ...(bindAddress !== undefined ? { bindAddress } : {}),
        ...(tailscaleHttps !== undefined ? { tailscaleHttps } : {}),
      });
      applyRelayState(next);
      if (next.error) {
        toastManager.add({
          type: "error",
          title: "Could not start Mobile & LAN Relay",
          description: next.error,
        });
      } else if (enabled || bindAddress === undefined) {
        // Picking an interface while the relay is off only stores the choice.
        toastManager.add({
          type: "success",
          title: enabled ? "Mobile & LAN Relay enabled" : "Mobile & LAN Relay stopped",
          ...(enabled && next.bindAddress
            ? { description: `Listening on ${next.bindAddress}:${next.port}` }
            : {}),
        });
      }
    } catch (error) {
      toastManager.add({
        type: "error",
        title: "Could not update Mobile & LAN Relay",
        description: error instanceof Error ? error.message : String(error),
      });
    } finally {
      setBusy(false);
    }
  };

  const handleRotateCode = async () => {
    if (busy) return;
    setBusy(true);
    try {
      const next = await bridge.rotatePairingToken();
      applyRelayState(next);
      toastManager.add({
        type: "success",
        title: "Pairing code rotated",
        description: "Already paired devices stay connected.",
      });
    } catch (error) {
      toastManager.add({
        type: "error",
        title: "Could not rotate pairing code",
        description: error instanceof Error ? error.message : String(error),
      });
    } finally {
      setBusy(false);
    }
  };

  const handleCopyUrl = async (url: string) => {
    await copyTextToClipboard(url);
    toastManager.add({
      type: "success",
      title: "Copied pairing link",
    });
  };

  const handleStartRename = (session: DesktopLanRelayClientSession) => {
    setEditingSessionId(session.sessionId);
    setEditingName(session.customName?.trim() || session.label);
  };

  const handleSaveRename = async (sessionId: string) => {
    if (busy || !bridge.renameSession) {
      setEditingSessionId(null);
      return;
    }
    setBusy(true);
    try {
      const next = await bridge.renameSession({
        sessionId,
        name: editingName.trim() || null,
      });
      applyRelayState(next);
      setEditingSessionId(null);
    } catch (error) {
      toastManager.add({
        type: "error",
        title: "Could not rename device",
        description: error instanceof Error ? error.message : String(error),
      });
    } finally {
      setBusy(false);
    }
  };

  const handleRevokeSession = async (sessionId: string) => {
    if (busy) return;
    setBusy(true);
    try {
      const next = await bridge.revokeSession({ sessionId });
      applyRelayState(next);
      if (editingSessionId === sessionId) setEditingSessionId(null);
      toastManager.add({
        type: "success",
        title: "Device session revoked",
      });
    } catch (error) {
      toastManager.add({
        type: "error",
        title: "Could not revoke session",
        description: error instanceof Error ? error.message : String(error),
      });
    } finally {
      setBusy(false);
    }
  };

  const handleRevokeAll = async () => {
    if (busy) return;
    setBusy(true);
    try {
      const next = await bridge.revokeAllSessions();
      applyRelayState(next);
      setEditingSessionId(null);
      toastManager.add({
        type: "success",
        title: "Revoked all paired devices",
      });
    } catch (error) {
      toastManager.add({
        type: "error",
        title: "Could not revoke sessions",
        description: error instanceof Error ? error.message : String(error),
      });
    } finally {
      setBusy(false);
    }
  };

  const selectedInterface = state.interfaces.find((iface) => iface.address === state.bindAddress);
  const interfaceLabel = (iface: (typeof state.interfaces)[number]) =>
    `${iface.name} (${iface.kind === "tailscale" ? "Tailscale" : "LAN"}) · ${iface.address}`;
  const offlineSavedLabel =
    !selectedInterface && state.savedBindAddress
      ? `${state.savedInterfaceName || "Saved interface"} (${state.savedInterfaceKind === "tailscale" ? "Tailscale" : "LAN"}) · ${state.savedBindAddress} (offline)`
      : null;

  const onlineCount = state.activeSessions.filter((session) => session.isConnected).length;

  return (
    <SettingsSection title="Mobile & LAN access">
      <SettingsRow
        title="Enable LAN / Tailscale relay"
        description="Expose a token-gated reverse proxy on one network interface so you can pair your phone or tablet once over Wi-Fi or Tailscale. Paired devices and relay settings persist across restarts."
        status={
          isWaitingForInterface ? (
            <span className="inline-flex items-center gap-1.5 text-amber-600 dark:text-amber-400">
              <Spinner className="size-3" />
              <span>{state.error ?? "Waiting for saved network interface…"}</span>
            </span>
          ) : state.error ? (
            <span className="text-destructive">{state.error}</span>
          ) : state.enabled ? (
            `Listening on ${state.bindAddress}:${state.port} — pairing code ${state.pairingToken}`
          ) : (
            "Off (local loopback only)"
          )
        }
        control={
          <Switch
            checked={effectiveEnabled}
            disabled={busy || (!effectiveEnabled && state.interfaces.length === 0)}
            onCheckedChange={(checked) => void handleToggleEnabled(Boolean(checked))}
            aria-label="Enable LAN and Tailscale relay"
          />
        }
      >
        {state.enabled ? (
          <div className="mt-3 flex flex-col gap-4 border-t border-border/65 pt-3 sm:flex-row sm:items-start">
            {qrDataUrl ? (
              <div className="shrink-0 self-start rounded-xl border border-border/75 bg-white p-2 shadow-xs">
                <img src={qrDataUrl} alt="Mobile pairing QR code" className="size-36 select-none" />
              </div>
            ) : null}
            <div className="min-w-0 flex-1 space-y-2.5 text-ui-sm">
              <div>
                <div className="font-medium text-foreground">Pairing code</div>
                <div className="mt-1 flex flex-wrap items-center gap-2">
                  <code className="rounded-md border border-border/75 bg-muted/40 px-2 py-0.5 font-mono text-ui font-semibold tracking-wider text-foreground">
                    {state.pairingToken}
                  </code>
                  <Button size="xs" variant="outline" onClick={() => void handleRotateCode()}>
                    Rotate code
                  </Button>
                  {primaryPairingUrl ? (
                    <Button
                      size="xs"
                      variant="outline"
                      onClick={() => void handleCopyUrl(primaryPairingUrl)}
                    >
                      Copy pairing link
                    </Button>
                  ) : null}
                </div>
              </div>
              {tailscaleHttpsEnabled && state.tailscaleDnsName && state.httpsPairingUrl ? (
                <div className="space-y-1">
                  <div className="flex flex-wrap items-center gap-1.5 font-medium text-foreground">
                    <span>Tailscale HTTPS link</span>
                    <Badge variant="outline" size="sm">
                      Full PWA · HTTPS
                    </Badge>
                  </div>
                  <Button
                    size="chip"
                    variant="outline"
                    onClick={() => void handleCopyUrl(state.httpsPairingUrl!)}
                  >
                    https://{state.tailscaleDnsName}
                  </Button>
                </div>
              ) : null}
              {state.bindAddress && state.pairingUrl ? (
                <div className="space-y-1">
                  <div className="font-medium text-foreground">
                    {tailscaleHttpsEnabled && state.httpsPairingUrl
                      ? "Direct HTTP fallback"
                      : "Pairing link"}
                  </div>
                  <Button
                    size="chip"
                    variant="outline"
                    onClick={() => void handleCopyUrl(state.pairingUrl!)}
                  >
                    http://{state.bindAddress}:{state.port}
                  </Button>
                </div>
              ) : null}
            </div>
          </div>
        ) : null}
      </SettingsRow>

      <SettingsRow
        title="Tailscale HTTPS (Full PWA)"
        description="Expose the relay over trusted HTTPS via `tailscale serve` so mobile browsers remove the Not Secure badge and unlock PWA installation, Service Worker offline host switching, microphone, and clipboard."
        status={
          state.tailscaleHttpsError ? (
            <span className="text-destructive">{state.tailscaleHttpsError}</span>
          ) : state.tailscaleDnsName ? (
            tailscaleHttpsEnabled && state.enabled ? (
              `Serving HTTPS at https://${state.tailscaleDnsName}`
            ) : (
              `Detected MagicDNS host: ${state.tailscaleDnsName}`
            )
          ) : (
            "Connect Tailscale with MagicDNS and HTTPS certificates enabled to use this option."
          )
        }
        control={
          <Switch
            checked={tailscaleHttpsEnabled}
            disabled={busy || (!tailscaleHttpsEnabled && !state.tailscaleHttpsAvailable)}
            onCheckedChange={(checked) =>
              void handleToggleEnabled(effectiveEnabled, undefined, Boolean(checked))
            }
            aria-label="Enable Tailscale HTTPS via tailscale serve"
          />
        }
      />

      <SettingsRow
        title="Network interface"
        description="The relay listens only on this address. Your selection is saved across restarts."
        status={
          state.interfaces.length === 0
            ? "No private LAN or Tailscale IPv4 interface detected."
            : undefined
        }
        control={
          <SettingsSelectControl
            value={state.bindAddress}
            disabled={busy || (state.interfaces.length === 0 && !offlineSavedLabel)}
            onValueChange={(address) => void handleToggleEnabled(effectiveEnabled, address)}
            ariaLabel="Relay network interface"
            triggerClassName="w-full sm:w-72"
            valueContent={
              selectedInterface ? interfaceLabel(selectedInterface) : (offlineSavedLabel ?? "None")
            }
          >
            {offlineSavedLabel && state.savedBindAddress ? (
              <SelectItem hideIndicator value={state.savedBindAddress}>
                {offlineSavedLabel}
              </SelectItem>
            ) : null}
            {state.interfaces.map((iface) => (
              <SelectItem hideIndicator key={iface.address} value={iface.address}>
                {interfaceLabel(iface)}
              </SelectItem>
            ))}
          </SettingsSelectControl>
        }
      />

      <SettingsRow
        title={`Paired devices (${state.activeSessions.length})`}
        description={
          state.activeSessions.length === 0
            ? "No devices paired yet. Enable the relay above and scan the QR code to pair once."
            : onlineCount > 0
              ? `${onlineCount} online now · Paired devices stay remembered after restarting Saint.`
              : "All paired devices are currently offline · They will reconnect automatically without re-pairing."
        }
        control={
          state.activeSessions.length > 0 ? (
            <Button
              size="xs"
              variant="destructive-outline"
              disabled={busy}
              onClick={() => void handleRevokeAll()}
            >
              Revoke all
            </Button>
          ) : undefined
        }
      />

      {state.activeSessions.map((session) => {
        const isEditing = editingSessionId === session.sessionId;
        const displayName = session.customName?.trim() || session.label;
        const subtitleParts = [
          session.isConnected ? "Online" : "Offline",
          session.remoteAddress,
          `Paired ${formatPairedDateTime(session.createdAt)}`,
          `Active ${formatRelativeTime(session.lastSeenAt)}`,
        ];
        return (
          <SettingsListRow
            key={session.sessionId}
            align="start"
            title={
              isEditing ? (
                <div className="flex flex-wrap items-center gap-1.5">
                  <Input
                    value={editingName}
                    onChange={(event) => setEditingName(event.target.value)}
                    onKeyDown={(event) => {
                      if (event.key === "Enter") {
                        event.preventDefault();
                        void handleSaveRename(session.sessionId);
                      } else if (event.key === "Escape") {
                        event.preventDefault();
                        setEditingSessionId(null);
                      }
                    }}
                    aria-label="Device name"
                    className="h-7 w-48 text-ui-sm"
                    autoFocus
                  />
                  <Button
                    size="xs"
                    variant="default"
                    disabled={busy}
                    onClick={() => void handleSaveRename(session.sessionId)}
                  >
                    Save
                  </Button>
                  <Button
                    size="xs"
                    variant="ghost"
                    disabled={busy}
                    onClick={() => setEditingSessionId(null)}
                  >
                    Cancel
                  </Button>
                </div>
              ) : (
                <div className="flex min-w-0 flex-wrap items-center gap-2">
                  <span
                    aria-hidden
                    className={cn(
                      "size-2 shrink-0 rounded-full",
                      session.isConnected ? "bg-emerald-500" : "bg-muted-foreground/45",
                    )}
                  />
                  <span className="truncate font-medium text-foreground">{displayName}</span>
                  <Badge variant="outline" size="sm">
                    {session.pairedVia === "qr" ? "QR" : "Code"}
                  </Badge>
                  {session.isPwa ? (
                    <Badge variant="outline" size="sm">
                      PWA
                    </Badge>
                  ) : null}
                </div>
              )
            }
            description={subtitleParts.join(" · ")}
            actions={
              <div className="flex flex-wrap items-center gap-1.5">
                {!isEditing && bridge.renameSession ? (
                  <Button
                    size="xs"
                    variant="ghost"
                    disabled={busy}
                    onClick={() => handleStartRename(session)}
                  >
                    Rename
                  </Button>
                ) : null}
                <Button
                  size="xs"
                  variant="destructive-outline"
                  disabled={busy}
                  onClick={() => void handleRevokeSession(session.sessionId)}
                >
                  Revoke
                </Button>
              </div>
            }
          />
        );
      })}
    </SettingsSection>
  );
});
