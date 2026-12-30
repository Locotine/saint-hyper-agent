// FILE: hostBrowserRelay.ts
// Purpose: Lets agents on a connected host use the in-app browser of this computer: runs the
//          tool calls the host streams here, in tabs of the calling thread, and answers them.
// Layer: Web host connections
// Exports: serveHostBrowser, HostBrowserRelayDeps

import type {
  BrowserRelayEvent,
  BrowserRelayOutcome,
  BrowserRelayRequest,
  DesktopBridge,
} from "@saint/contracts";

import { isRemoteForwardableLoopbackUrl } from "../lib/remoteServerForward";

type DesktopBrowser = Pick<DesktopBridge["browser"], "runHostTool" | "cancelHostTool">;

export interface HostBrowserRelayDeps {
  /** The browser of the desktop app; a plain web client has none and serves nothing. */
  readonly browser: DesktopBrowser | undefined;
  readonly subscribe: (listener: (event: BrowserRelayEvent) => void) => () => void;
  readonly answer: (input: { requestId: string } & BrowserRelayOutcome) => Promise<unknown>;
  /** Whether the thread belongs to this computer or to another host. */
  readonly isForeignThread: (threadId: BrowserRelayRequest["threadId"]) => boolean;
  /** Opens a loopback address of the host on this computer; rejects when it cannot. */
  readonly forwardUrl: (url: string) => Promise<string>;
}

function refused(code: string, message: string, phase: string): BrowserRelayOutcome {
  return {
    error: { code, message, retryable: false, phase, effectMayHaveCommitted: false },
  };
}

/** `localhost:5173` is an address too: the browser would open it on this computer. */
function hostLoopbackUrl(url: unknown): string | null {
  if (typeof url !== "string") return null;
  const trimmed = url.trim();
  const absolute = /^[a-z][a-z\d+.-]*:\/\//i.test(trimmed) ? trimmed : `http://${trimmed}`;
  return isRemoteForwardableLoopbackUrl(absolute) ? absolute : null;
}

/** Serves the host until the returned function is called. */
export function serveHostBrowser(deps: HostBrowserRelayDeps): () => void {
  const runTool = deps.browser?.runHostTool;
  if (!runTool) return () => undefined;
  const running = new Set<string>();

  const run = async (request: BrowserRelayRequest): Promise<BrowserRelayOutcome | null> => {
    const { requestId, threadId, tool, files } = request;
    if (deps.isForeignThread(threadId)) {
      return refused(
        "BrowserTabScopeViolation",
        "The requested browser tab is outside this thread's scope.",
        "routing",
      );
    }
    let args = request.arguments;
    const loopback = hostLoopbackUrl(args.url);
    if (loopback) {
      try {
        args = { ...args, url: await deps.forwardUrl(loopback) };
      } catch (error) {
        const reason = error instanceof Error ? error.message : String(error);
        return refused(
          "BrowserNavigationBlocked",
          `This address is on the host, and its port could not be opened on the user's computer: ${reason}`,
          "navigation",
        );
      }
    }
    // Stopped while its port was being forwarded.
    if (!running.has(requestId)) return null;
    return runTool({ requestId, threadId, tool, arguments: args, ...(files ? { files } : {}) });
  };

  const stop = (requestId: string) => {
    if (!running.delete(requestId)) return;
    void deps.browser?.cancelHostTool?.(requestId).catch(() => undefined);
  };

  const unsubscribe = deps.subscribe((event) => {
    if (event.type === "cancel") {
      stop(event.requestId);
      return;
    }
    const { requestId } = event;
    running.add(requestId);
    void run(event)
      .catch((error: unknown) =>
        refused(
          "BrowserMalformedResponse",
          error instanceof Error ? error.message : String(error),
          "runtime",
        ),
      )
      .then((outcome) => {
        // The host no longer waits for a stopped call.
        if (!running.delete(requestId) || !outcome) return undefined;
        return deps.answer({ requestId, ...outcome });
      })
      .catch((error: unknown) => {
        console.warn("Could not send a browser result to the host", error);
      });
  });

  return () => {
    unsubscribe();
    for (const requestId of [...running]) stop(requestId);
  };
}
