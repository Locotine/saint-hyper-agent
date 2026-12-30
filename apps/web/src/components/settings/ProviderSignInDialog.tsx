// FILE: ProviderSignInDialog.tsx
// Purpose: Human-in-the-loop provider authentication in the shared isolated terminal, on the
//          host it renders for (this computer outside a `HostScope`).
// Layer: Settings UI

import { ThreadId, type ProviderKind } from "@saint/contracts";
import { LOCAL_HOST_ID } from "@saint/shared/hostId";
import { PROVIDER_AUTHENTICATION } from "@saint/shared/providerCliProfiles";
import { useCallback, useEffect, useRef, useState } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useRefreshProviderStatusesNow } from "~/hooks/useProviderStatusRefresh";
import { apiFor, useHostId } from "~/hosts/hostScope";
import { hostStores } from "~/hosts/hostStores";
import { projectApiFor } from "~/lib/projectReactQuery";
import { serverConfigQueryOptions, serverQueryKeys } from "~/lib/serverReactQuery";
import { terminalEventDispatcher } from "../terminal/terminalEventDispatcher";
import TerminalViewport from "../terminal/TerminalViewport";
import type { TerminalRuntimeStatus } from "../terminal/terminalRuntimeTypes";
import { disposeAndCloseTerminalSession } from "../terminal/terminalSession";
import { Button } from "../ui/button";
import {
  Dialog,
  DialogPopup,
  DialogHeader,
  DialogTitle,
  DialogDescription,
  DialogFooter,
} from "../ui/dialog";

const ignoreMetadata = () => {};

export default function ProviderSignInDialog(props: {
  provider: ProviderKind;
  instanceId: string;
  accountLabel: string;
  /**
   * The saved login expired but still reads as authenticated, so only a finished login
   * command proves a new one.
   */
  savedLoginExpired?: boolean;
  onClose: (signedIn: boolean) => void;
}) {
  const [session] = useState(() => ({
    threadId: ThreadId.makeUnsafe(`provider-auth-${crypto.randomUUID()}`),
    terminalId: "sign-in",
  }));
  const hostId = useHostId();
  const config = useQuery(serverConfigQueryOptions(hostId));
  const queryClient = useQueryClient();
  const refresh = useRefreshProviderStatusesNow(hostId);
  const refreshRef = useRef(refresh);
  refreshRef.current = refresh;
  const [runtimeStatus, setRuntimeStatus] = useState<TerminalRuntimeStatus>("connecting");
  const [closing, setClosing] = useState(false);
  const closingRef = useRef(false);
  const [checking, setChecking] = useState(false);
  const [result, setResult] = useState<string | null>(null);
  const [optionsSent, setOptionsSent] = useState(false);
  const alive = useRef(true);
  const signedIn = useRef(false);
  const checkInFlight = useRef(false);
  const method = PROVIDER_AUTHENTICATION[props.provider];
  const savedLoginExpired = props.savedLoginExpired === true;
  const interactiveCommand = "interactiveCommand" in method ? method.interactiveCommand : null;

  const checkStatus = useCallback(async () => {
    if (checkInFlight.current) return;
    checkInFlight.current = true;
    setChecking(true);
    const statuses = await refreshRef.current({ silent: true });
    checkInFlight.current = false;
    if (!alive.current) return;
    setChecking(false);
    const status = statuses?.find(
      (entry) => (entry.instanceId ?? entry.provider) === props.instanceId,
    );
    if (!savedLoginExpired) signedIn.current = status?.authStatus === "authenticated";
    setResult(
      status?.authStatus === "authenticated"
        ? props.provider === "claudeAgent"
          ? hostId === LOCAL_HOST_ID
            ? "Signed in locally. You can close this window; usage is checked separately."
            : "Signed in on the host. You can close this window; usage is checked separately."
          : "Authenticated. You can close this window."
        : status?.authStatus === "unauthenticated"
          ? "This account is not authenticated yet. Complete the sign-in steps and check again."
          : "Authentication could not be verified. Complete the provider's steps and check again; some providers do not expose a login status.",
    );
    // Native account preparation can save its isolated roots server-side.
    void queryClient.invalidateQueries({ queryKey: serverQueryKeys.settings() });
    void queryClient.invalidateQueries({ queryKey: serverQueryKeys.allProviderUsage(hostId) });
  }, [hostId, props.instanceId, props.provider, queryClient, savedLoginExpired]);

  useEffect(() => {
    if (!savedLoginExpired) return;
    // Follows a host across reconnects, which bring it a new connection.
    return terminalEventDispatcher.subscribe(
      hostId,
      session.threadId,
      session.terminalId,
      (event) => {
        if (event.type !== "exited") return;
        signedIn.current = event.exitCode === 0;
        if (signedIn.current) void checkStatus();
        else setResult("The sign-in stopped before it finished. Close this window and try again.");
      },
    );
  }, [checkStatus, hostId, savedLoginExpired, session]);

  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
      // Strict Mode replays setup/cleanup without closing the window. Allow
      // that synchronous setup to reclaim ownership before disposing the PTY.
      queueMicrotask(() => {
        if (alive.current) return;
        void disposeAndCloseTerminalSession({
          api: apiFor(hostId),
          hostId,
          ...session,
          requireStructuredClose: true,
        })
          .catch(() => undefined)
          .then(() => {
            void queryClient.invalidateQueries({ queryKey: serverQueryKeys.settings() });
            void queryClient.invalidateQueries({
              queryKey: serverQueryKeys.allProviderUsage(hostId),
            });
            void refreshRef.current({ silent: true });
          });
      });
    };
  }, [hostId, session, queryClient]);

  const close = async () => {
    if (closingRef.current) return;
    closingRef.current = true;
    setClosing(true);
    try {
      // A host out of reach cannot confirm the close; its window must still go away.
      const reachable = hostId === LOCAL_HOST_ID || hostStores.status(hostId).status === "live";
      await disposeAndCloseTerminalSession({
        api: reachable ? apiFor(hostId) : undefined,
        hostId,
        ...session,
        requireStructuredClose: reachable,
      });
      await queryClient.invalidateQueries({ queryKey: serverQueryKeys.settings() });
      if (alive.current) props.onClose(signedIn.current);
    } catch (error) {
      if (alive.current)
        setResult(
          error instanceof Error
            ? error.message
            : "Unable to stop sign-in. Retry closing this window.",
        );
    } finally {
      closingRef.current = false;
      if (alive.current) setClosing(false);
    }
  };

  const showSignInOptions = async () => {
    if (!interactiveCommand || optionsSent) return;
    setOptionsSent(true);
    try {
      await projectApiFor(hostId).terminal.write({ ...session, data: `${interactiveCommand}\r` });
    } catch (error) {
      if (!alive.current) return;
      setOptionsSent(false);
      setResult(error instanceof Error ? error.message : "Unable to open sign-in options.");
    }
  };

  return (
    <Dialog
      open
      onOpenChange={(open) => {
        if (!open) void close();
      }}
    >
      <DialogPopup className="max-w-3xl" showCloseButton={false}>
        <DialogHeader>
          <DialogTitle>Sign in to {props.accountLabel}</DialogTitle>
          <DialogDescription>
            {method.instructions} This runs on the Saint server machine for the selected account.
          </DialogDescription>
        </DialogHeader>
        <div className="h-[min(55vh,28rem)] min-h-48 overflow-hidden rounded-xl border border-border mx-5">
          {config.data?.cwd ? (
            <TerminalViewport
              {...session}
              cwd={config.data.cwd}
              providerAuthInstanceId={props.instanceId}
              terminalLabel={`Sign in · ${props.accountLabel}`}
              onSessionExited={() => {
                if (!savedLoginExpired) void checkStatus();
              }}
              onRuntimeStatusChange={setRuntimeStatus}
              onTerminalMetadataChange={ignoreMetadata}
              onTerminalActivityChange={ignoreMetadata}
              focusRequestId={0}
              autoFocus
              isVisible
            />
          ) : (
            <p className="p-3 text-ui-sm">
              {config.isError ? "Unable to connect to the Saint server." : "Connecting…"}
            </p>
          )}
        </div>
        <p className="mx-5 mt-3 text-ui-sm text-muted-foreground" role="status">
          {result ??
            (runtimeStatus === "error"
              ? "Sign-in could not start. Check the terminal error, close this window and retry."
              : "Follow the provider's prompts. Opening the browser does not confirm authentication.")}
        </p>
        <DialogFooter>
          {interactiveCommand ? (
            <Button
              variant="outline"
              disabled={runtimeStatus !== "ready" || optionsSent || closing}
              onClick={() => void showSignInOptions()}
            >
              Sign-in options
            </Button>
          ) : null}
          {savedLoginExpired ? null : (
            <Button
              variant="outline"
              disabled={closing || checking || runtimeStatus === "connecting"}
              onClick={() => void checkStatus()}
            >
              {checking ? "Checking…" : "Check authentication"}
            </Button>
          )}
          <Button disabled={closing} onClick={() => void close()}>
            {closing ? "Closing…" : runtimeStatus === "exited" ? "Close" : "Cancel / close"}
          </Button>
        </DialogFooter>
      </DialogPopup>
    </Dialog>
  );
}
