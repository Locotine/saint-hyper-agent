// FILE: remoteServerForward.ts
// Purpose: Opens a remote host's dev server on this computer through the desktop's SSH port
//          forward (Tauri only), and detects remote loopback URLs typed or clicked in the UI.
// Layer: Web platform bridge
// Exports: remoteServerForwarder, isRemoteForwardableLoopbackUrl, resolveRemoteBrowserUrl,
//          forwardRemoteHostUrl, resetForwardedLocalOriginsForTests

import type { DesktopBridge } from "@saint/contracts";

import { remoteSshBridge } from "./devLoopbackHosts";
import { isLoopbackHostname } from "./loopbackHostname";

type ForwardPort = NonNullable<NonNullable<DesktopBridge["remoteSsh"]>["forwardPort"]>;

// Tracks local origins already created by SSH port forwarding (e.g. `http://127.0.0.1:49812`)
// so navigating within a forwarded origin never tries to re-forward the ephemeral local port.
const forwardedLocalOrigins = new Set<string>();

export function resetForwardedLocalOriginsForTests(): void {
  forwardedLocalOrigins.clear();
}

/**
 * True when `rawUrl` targets a loopback/wildcard dev-server address (`localhost`, `*.localhost`,
 * `127.0.0.1`, `[::1]`, `0.0.0.0`) that has not already been rewritten to a local SSH-forwarded
 * origin.
 */
export function isRemoteForwardableLoopbackUrl(rawUrl: string): boolean {
  try {
    const parsed = new URL(rawUrl);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
      return false;
    }
    if (forwardedLocalOrigins.has(parsed.origin)) {
      return false;
    }
    const hostname = parsed.hostname.replace(/^\[|\]$/g, "").toLowerCase();
    return hostname === "0.0.0.0" || isLoopbackHostname(hostname);
  } catch {
    return false;
  }
}

/**
 * Forwards `rawUrl` over SSH when it points at a remote loopback dev server; non-loopback URLs
 * and already-forwarded local origins pass straight through unchanged.
 */
export async function resolveRemoteBrowserUrl(
  rawUrl: string,
  forwarder: ((url: string) => Promise<string>) | null,
): Promise<string> {
  if (!forwarder || !isRemoteForwardableLoopbackUrl(rawUrl)) {
    return rawUrl;
  }
  return forwarder(rawUrl);
}

/**
 * A function that forwards a server URL listed by the SSH host `host` and resolves to the local
 * URL, or null where the shell cannot forward (Electron, browsers): remote servers are then not
 * openable. A null `host` (its live state not loaded yet) rejects instead of guessing.
 */
export function remoteServerForwarder(
  host: string | null,
  forwardPort: ForwardPort | undefined = remoteSshBridge()?.forwardPort,
): ((url: string) => Promise<string>) | null {
  if (!forwardPort) return null;
  return async (url) => {
    if (!host) throw new Error("This chat's SSH host is not connected.");
    const target = new URL(url);
    const remotePort = Number(target.port) || (target.protocol === "https:" ? 443 : 80);
    const local = new URL(await forwardPort({ host, remotePort }));
    const basePrefix = local.pathname.replace(/\/+$/, "");
    const usesLanRelayHost = !isLoopbackHostname(local.hostname);
    target.hostname = local.hostname;
    target.port = local.port;
    if ((basePrefix && basePrefix !== "/") || usesLanRelayHost) {
      // LAN relay listeners (path-proxied or isolated LAN/Tailscale ports) terminate plain HTTP;
      // direct desktop loopback SSH forwards preserve the target's scheme.
      target.protocol = local.protocol;
    }
    if (basePrefix && basePrefix !== "/") {
      const suffix = target.pathname.startsWith("/") ? target.pathname : `/${target.pathname}`;
      target.pathname = `${basePrefix}${suffix}`;
    }
    forwardedLocalOrigins.add(target.origin);
    return target.toString();
  };
}

/**
 * The address that opens SSH host `host`'s `rawUrl` on this computer. Rejects when the port cannot
 * be forwarded: the unchanged loopback URL would open whatever listens there on this machine.
 */
export async function forwardRemoteHostUrl(rawUrl: string, host: string | null): Promise<string> {
  const forwarder = remoteServerForwarder(host);
  if (!forwarder && isRemoteForwardableLoopbackUrl(rawUrl)) {
    throw new Error("SSH port forwarding is unavailable in this window.");
  }
  return resolveRemoteBrowserUrl(rawUrl, forwarder);
}
