// FILE: GitLabAuthControl.tsx
// Purpose: Remote-host GitLab ephemeral session (`gitlab-login`) status icon and device-flow dialog.

import type { GitLabAuthStatus } from "@saint/contracts";
import type { HostId } from "@saint/shared/hostId";
import { useCallback, useEffect, useRef, useState, useSyncExternalStore } from "react";

import { apiFor } from "~/hosts/hostApi";
import { hostConnections } from "~/hosts/hostConnectionRegistry";
import { readLocalNativeApi } from "~/nativeApi";
import { addHostWsTransportStateListener } from "~/wsTransportEvents";
import { SidebarIconButton } from "./SidebarIconButton";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import {
  Dialog,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogPanel,
  DialogPopup,
  DialogTitle,
} from "./ui/dialog";
import { toastManager } from "./ui/toast";

function KeyGlyph(props: { readonly className?: string }) {
  return (
    <svg
      aria-hidden="true"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="2"
      strokeLinecap="round"
      strokeLinejoin="round"
      className={props.className}
    >
      <circle cx="7.5" cy="15.5" r="4.5" />
      <path d="m21 2-9.6 9.6" />
      <path d="m15.5 7.5 3 3L22 7l-3-3" />
    </svg>
  );
}

function formatExpiryTime(expiresAt: string | null): string | null {
  if (!expiresAt) return null;
  const ms = Date.parse(expiresAt);
  if (!Number.isFinite(ms)) return null;
  return new Date(ms).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
}

const GITLAB_URL_STORAGE_PREFIX = "saint:gitlab-url:v1:";
const INITIAL_STATUS_RETRY_DELAYS_MS = [1_000, 3_000, 6_000] as const;

const subscribeHostConnections = (listener: () => void) => hostConnections.subscribe(listener);
const getServerHostTransport = () => undefined;

function readStoredGitLabUrl(hostId: HostId): string {
  try {
    return window.localStorage.getItem(`${GITLAB_URL_STORAGE_PREFIX}${hostId}`) ?? "";
  } catch {
    return "";
  }
}

function writeStoredGitLabUrl(hostId: HostId, value: string): void {
  try {
    const trimmed = value.trim();
    const key = `${GITLAB_URL_STORAGE_PREFIX}${hostId}`;
    if (trimmed) {
      window.localStorage.setItem(key, trimmed);
    } else {
      window.localStorage.removeItem(key);
    }
  } catch {
    // Ignore storage access errors.
  }
}

export function GitLabAuthControl(props: {
  readonly hostId: HostId;
  readonly host: string;
  readonly offline: boolean;
}) {
  const { hostId, host, offline } = props;
  const [status, setStatus] = useState<GitLabAuthStatus | null>(null);
  const [dialogOpen, setDialogOpen] = useState(false);
  const [busy, setBusy] = useState(false);
  const [gitlabUrlInput, setGitlabUrlInput] = useState(() => readStoredGitLabUrl(hostId));
  const notifiedExpiredRef = useRef(false);
  const hostTransport = useSyncExternalStore(
    subscribeHostConnections,
    () => hostConnections.peek(hostId),
    getServerHostTransport,
  );

  useEffect(() => {
    setGitlabUrlInput(readStoredGitLabUrl(hostId));
  }, [hostId]);

  useEffect(() => {
    if (status?.gitlabUrl && !gitlabUrlInput.trim()) {
      setGitlabUrlInput(status.gitlabUrl);
      writeStoredGitLabUrl(hostId, status.gitlabUrl);
    }
  }, [gitlabUrlInput, hostId, status?.gitlabUrl]);

  const resolveAuthApi = useCallback(() => {
    const api = apiFor(hostId);
    return api?.git?.gitLabAuth ?? null;
  }, [hostId]);

  const refreshStatus = useCallback(async (): Promise<boolean> => {
    const authApi = resolveAuthApi();
    if (!authApi) return false;
    try {
      const next = await authApi.status();
      setStatus(next);
      return true;
    } catch {
      // Older remote servers may not implement gitLabAuth yet, or the socket may still be warming up.
      return false;
    }
  }, [resolveAuthApi]);

  useEffect(() => {
    if (offline) {
      setStatus(null);
      notifiedExpiredRef.current = false;
      return;
    }

    let cancelled = false;
    let retryTimer: number | null = null;
    let retryIndex = 0;

    const clearRetryTimer = () => {
      if (retryTimer !== null) {
        window.clearTimeout(retryTimer);
        retryTimer = null;
      }
    };

    const runRefresh = async () => {
      clearRetryTimer();
      const loaded = await refreshStatus();
      if (cancelled || loaded) return;
      const delayMs = INITIAL_STATUS_RETRY_DELAYS_MS[retryIndex];
      if (delayMs === undefined) return;
      retryIndex += 1;
      retryTimer = window.setTimeout(() => {
        retryTimer = null;
        void runRefresh();
      }, delayMs);
    };

    void runRefresh();

    const unsubscribeTransportState = addHostWsTransportStateListener(hostId, (state) => {
      if (cancelled || state !== "open") return;
      retryIndex = 0;
      void runRefresh();
    });

    return () => {
      cancelled = true;
      clearRetryTimer();
      unsubscribeTransportState();
    };
  }, [hostId, hostTransport, offline, refreshStatus]);

  // Poll status while a device-authorization flow is waiting for browser approval.
  useEffect(() => {
    if (offline || !status?.pendingFlow) return;
    const timer = window.setInterval(() => {
      void refreshStatus();
    }, 1500);
    return () => window.clearInterval(timer);
  }, [offline, refreshStatus, status?.pendingFlow]);

  // Recheck right after the known expiry timestamp so the icon transitions cleanly to expired.
  useEffect(() => {
    if (offline || !status?.authenticated || !status.expiresAt) return;
    const expiresMs = Date.parse(status.expiresAt);
    if (!Number.isFinite(expiresMs)) return;
    const delayMs = Math.max(1_000, expiresMs - Date.now() + 1_500);
    const timer = window.setTimeout(() => {
      void refreshStatus();
    }, delayMs);
    return () => window.clearTimeout(timer);
  }, [offline, refreshStatus, status?.authenticated, status?.expiresAt]);

  // Notify once when a previously active session expires so the user can re-login seamlessly.
  useEffect(() => {
    if (!status?.expired) {
      notifiedExpiredRef.current = false;
      return;
    }
    if (notifiedExpiredRef.current) return;
    notifiedExpiredRef.current = true;
    toastManager.add({
      type: "warning",
      title: `GitLab session on ${host} expired`,
      description:
        "Click the key icon on this host to sign in again without interrupting running sessions.",
    });
  }, [host, status?.expired]);

  const handleStartLogin = useCallback(async () => {
    const authApi = resolveAuthApi();
    if (!authApi) return;
    setBusy(true);
    try {
      const trimmedUrl = gitlabUrlInput.trim();
      writeStoredGitLabUrl(hostId, trimmedUrl);
      const next = await authApi.startLogin(trimmedUrl ? { gitlabUrl: trimmedUrl } : {});
      setStatus(next);
    } catch (error) {
      toastManager.add({
        type: "error",
        title: "Unable to start GitLab sign-in",
        description: error instanceof Error ? error.message : String(error),
      });
    } finally {
      setBusy(false);
    }
  }, [gitlabUrlInput, hostId, resolveAuthApi]);

  const handleCancelLogin = useCallback(async () => {
    const authApi = resolveAuthApi();
    if (!authApi) return;
    setBusy(true);
    try {
      const next = await authApi.cancelLogin();
      setStatus(next);
    } finally {
      setBusy(false);
    }
  }, [resolveAuthApi]);

  const handleLogout = useCallback(async () => {
    const authApi = resolveAuthApi();
    if (!authApi) return;
    setBusy(true);
    try {
      const next = await authApi.logout();
      setStatus(next);
      toastManager.add({
        type: "success",
        title: `Signed out of GitLab on ${host}`,
      });
    } catch (error) {
      toastManager.add({
        type: "error",
        title: "Unable to sign out of GitLab",
        description: error instanceof Error ? error.message : String(error),
      });
    } finally {
      setBusy(false);
    }
  }, [host, resolveAuthApi]);

  const handleOpenVerificationUrl = useCallback((url: string) => {
    const localApi = readLocalNativeApi();
    if (localApi?.shell?.openExternal) {
      void localApi.shell.openExternal(url);
      return;
    }
    window.open(url, "_blank", "noopener,noreferrer");
  }, []);

  if (offline || !status?.available) {
    return null;
  }

  const expiryLabel = formatExpiryTime(status.expiresAt);
  const tooltipText = status.authenticated
    ? expiryLabel
      ? `Signed in to GitLab until ${expiryLabel} (click to manage or sign out)`
      : "Signed in to GitLab (click to manage or sign out)"
    : status.pendingFlow
      ? "Waiting for GitLab authorization…"
      : status.expired
        ? `GitLab session on ${host} expired — click to sign in again`
        : `Sign in to GitLab on ${host}`;

  return (
    <>
      <SidebarIconButton
        icon={KeyGlyph}
        label={tooltipText}
        tooltip={tooltipText}
        tooltipSide="top"
        iconClassName={
          status.authenticated
            ? "size-3.5 text-emerald-500"
            : status.pendingFlow
              ? "size-3.5 text-amber-500 animate-pulse"
              : status.expired
                ? "size-3.5 text-destructive"
                : "size-3.5"
        }
        className="mr-0.5 opacity-100"
        onClick={() => {
          setDialogOpen(true);
          void refreshStatus();
        }}
      />

      <Dialog open={dialogOpen} onOpenChange={setDialogOpen}>
        <DialogPopup className="max-w-md">
          <DialogHeader>
            <DialogTitle>GitLab on {host}</DialogTitle>
            <DialogDescription>
              Ephemeral in-memory session (up to 2 hours). Signing in again immediately refreshes
              tokens for Git UI, Claude/Codex, and open terminals without interrupting your remote
              session.
            </DialogDescription>
          </DialogHeader>

          <DialogPanel className="space-y-3 text-ui">
            <div className="space-y-1.5">
              <label
                htmlFor={`gitlab-url-${hostId}`}
                className="block font-medium text-ui-xs text-muted-foreground"
              >
                GitLab URL
              </label>
              <Input
                id={`gitlab-url-${hostId}`}
                type="url"
                inputMode="url"
                autoCapitalize="none"
                autoCorrect="off"
                spellCheck={false}
                placeholder="https://gitlab.example.com (leave blank for host default)"
                value={gitlabUrlInput}
                disabled={busy || Boolean(status.pendingFlow)}
                onChange={(event) => {
                  const nextValue = event.target.value;
                  setGitlabUrlInput(nextValue);
                  writeStoredGitLabUrl(hostId, nextValue);
                }}
              />
            </div>

            {status.authenticated ? (
              <div className="space-y-1 rounded-md border border-emerald-500/30 bg-emerald-500/10 p-3">
                <div className="font-medium text-emerald-600 dark:text-emerald-400">
                  Signed in to GitLab{expiryLabel ? ` until ${expiryLabel}` : ""}
                </div>
                {status.statusText ? (
                  <p className="break-words text-ui-xs text-muted-foreground">
                    {status.statusText}
                  </p>
                ) : null}
              </div>
            ) : status.expired && !status.pendingFlow ? (
              <div className="space-y-1 rounded-md border border-amber-500/40 bg-amber-500/10 p-3">
                <div className="font-medium text-amber-700 dark:text-amber-300">
                  GitLab session expired
                </div>
                <p className="text-ui-xs text-muted-foreground">
                  Click Sign in again to issue a fresh token. Running chats and terminals on {host}{" "}
                  will continue uninterrupted.
                </p>
              </div>
            ) : null}

            {status.pendingFlow ? (
              <div className="space-y-3 rounded-md border border-border bg-muted/40 p-3">
                <div className="font-medium text-ui-sm">Waiting for GitLab authorization</div>

                {status.pendingFlow.userCode ? (
                  <div className="select-all rounded-md border border-border bg-background px-3 py-2 text-center font-mono font-semibold text-ui-lg tracking-widest">
                    {status.pendingFlow.userCode}
                  </div>
                ) : null}

                {status.pendingFlow.verificationUrl ? (
                  <Button
                    type="button"
                    variant="default"
                    size="sm"
                    className="w-full"
                    onClick={() => handleOpenVerificationUrl(status.pendingFlow!.verificationUrl!)}
                  >
                    Open GitLab authorization page
                  </Button>
                ) : null}

                {!status.pendingFlow.verificationUrl && !status.pendingFlow.userCode ? (
                  <pre className="max-h-36 overflow-auto whitespace-pre-wrap rounded bg-background p-2 font-mono text-ui-xs text-muted-foreground">
                    {status.pendingFlow.rawOutput || "Starting GitLab sign-in…"}
                  </pre>
                ) : null}

                <div className="rounded-md border border-amber-500/30 bg-amber-500/10 p-2 text-ui-xs text-amber-700 dark:text-amber-300">
                  Only click Authorize if the code in your browser matches the code shown above.
                </div>
              </div>
            ) : null}

            {status.lastError ? (
              <div className="break-words rounded-md border border-destructive/30 bg-destructive/10 p-2.5 text-ui-xs text-destructive">
                {status.lastError}
              </div>
            ) : null}
          </DialogPanel>

          <DialogFooter>
            {status.pendingFlow ? (
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={busy}
                onClick={() => void handleCancelLogin()}
              >
                Cancel
              </Button>
            ) : status.authenticated ? (
              <>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  disabled={busy}
                  onClick={() => void handleStartLogin()}
                >
                  Sign in again
                </Button>
                <Button
                  type="button"
                  variant="destructive"
                  size="sm"
                  disabled={busy}
                  onClick={() => void handleLogout()}
                >
                  Sign out
                </Button>
              </>
            ) : (
              <Button
                type="button"
                variant="default"
                size="sm"
                disabled={busy}
                onClick={() => void handleStartLogin()}
              >
                {status.expired ? "Sign in again" : "Sign in to GitLab"}
              </Button>
            )}
          </DialogFooter>
        </DialogPopup>
      </Dialog>
    </>
  );
}
