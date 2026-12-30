// FILE: wsHttpUrl.ts
// Purpose: Resolves server HTTP URLs from the active WebSocket bridge so desktop <img>/download
// requests carry the same legacy startup token already used for the WS connection.
// Layer: Web utility
// Exports: resolveWsHttpUrl, resolveHostHttpUrl, toAttachmentPreviewUrl, hostAttachmentPreviewUrl,
//          hostTunnelOrigin

import { LOCAL_HOST_ID, type HostId } from "@saint/shared/hostId";
import { REMOTE_CLIENT_ID_PARAM } from "@saint/shared/remoteClientId";

import { isLoopbackHostname } from "~/lib/loopbackHostname";
import { hostConnections } from "../hosts/hostConnectionRegistry";

/**
 * The server URL baked in at build time (dev runner), or null. A dev build bakes in a
 * loopback URL; a phone opening the page through the LAN relay would dial its own
 * localhost, so such a page uses its own origin instead.
 */
export function buildTimeWsUrl(): string | null {
  const envUrl = import.meta.env.VITE_WS_URL as string | undefined;
  if (!envUrl) return null;
  if (typeof window === "undefined" || isLoopbackHostname(window.location.hostname)) return envUrl;
  try {
    return isLoopbackHostname(new URL(envUrl).hostname) ? null : envUrl;
  } catch {
    return envUrl;
  }
}

/**
 * Where a browser on this computer reaches a connected host's server: this end of its tunnel.
 * Null for this computer and when the host is reached another way, as from a paired phone.
 */
export function hostTunnelOrigin(hostId: HostId): string | null {
  if (hostId === LOCAL_HOST_ID) return null;
  const url = resolveHostHttpUrlOrNull(hostId, "/");
  if (!url) return null;
  const { hostname, origin, pathname } = new URL(url);
  return pathname === "/" && isLoopbackHostname(hostname) ? origin : null;
}

// Build a fully-qualified HTTP URL for `rawPath` against the same server the WS connection uses.
// On desktop the page is served from a custom protocol scheme, so <img>/<a download> with a
// relative path never reaches the server. We mirror the WS host and forward the legacy token
// query param so authenticated GET routes (attachments, local-image, …) can authorize the
// request without touching cookies.
export function resolveWsHttpUrl(rawPath: string, explicitWsUrl?: string | null): string {
  if (typeof window === "undefined") return rawPath;
  if (typeof explicitWsUrl === "string" && explicitWsUrl.length > 0) {
    return resolveHttpUrlAgainst(explicitWsUrl, rawPath);
  }
  const bridgeWsUrl = window.desktopBridge?.getWsUrl?.();
  const envWsUrl = buildTimeWsUrl();
  const wsCandidate =
    typeof bridgeWsUrl === "string" && bridgeWsUrl.length > 0
      ? bridgeWsUrl
      : typeof envWsUrl === "string" && envWsUrl.length > 0
        ? envWsUrl
        : null;
  return resolveHttpUrlAgainst(wsCandidate, rawPath);
}

/**
 * Non-throwing variant of `resolveHostHttpUrl`: returns `null` when `hostId` is a remote host
 * without a live transport so render-time previews can stay idle instead of crashing.
 */
export function resolveHostHttpUrlOrNull(hostId: HostId, rawPath: string): string | null {
  if (hostId === LOCAL_HOST_ID) return resolveWsHttpUrl(rawPath);
  const wsUrl = hostConnections.peek(hostId)?.explicitUrl;
  if (!wsUrl) return null;
  return resolveHttpUrlAgainst(wsUrl, rawPath);
}

/**
 * Same as resolveWsHttpUrl, against the server `hostId` talks to. A remote host's URL is the
 * one its live transport uses (token included); with no live transport this throws instead of
 * falling back to this computer's server.
 */
export function resolveHostHttpUrl(hostId: HostId, rawPath: string): string {
  const url = resolveHostHttpUrlOrNull(hostId, rawPath);
  if (!url) throw new Error("This host is not connected.");
  return url;
}

function resolveHttpUrlAgainst(wsCandidate: string | null, rawPath: string): string {
  if (!wsCandidate) return new URL(rawPath, window.location.origin).toString();
  try {
    const wsUrl = new URL(wsCandidate);
    const protocol =
      wsUrl.protocol === "wss:" ? "https:" : wsUrl.protocol === "ws:" ? "http:" : wsUrl.protocol;
    const serverUrl = new URL(`${protocol}//${wsUrl.host}`);
    // Preserve any reverse-proxy path prefix carried on the WS URL (e.g.
    // `/api/remote-ssh/proxy/<hostKey>/` on paired LAN-relay phones) when joining
    // server-root-relative HTTP paths like `/attachments/...` or `/api/workspace/download`.
    // Ignore bare `/ws`, `/ws/bootstrap`, or `/ws/negotiate` endpoint segments.
    const trimmedPath = wsUrl.pathname.replace(/\/+$/, "");
    let normalizedPath = trimmedPath;
    for (const suffix of ["/ws/negotiate", "/ws/bootstrap", "/ws"]) {
      if (normalizedPath === suffix) {
        normalizedPath = "";
        break;
      }
      if (normalizedPath.endsWith(suffix)) {
        normalizedPath = normalizedPath.slice(0, -suffix.length);
        break;
      }
    }
    const basePrefix = normalizedPath.replace(/\/+$/, "");
    const effectiveRawPath =
      basePrefix &&
      basePrefix !== "/" &&
      rawPath.startsWith("/") &&
      rawPath !== basePrefix &&
      !rawPath.startsWith(`${basePrefix}/`)
        ? `${basePrefix}${rawPath}`
        : rawPath;
    const httpUrl = new URL(effectiveRawPath, serverUrl);
    const legacyToken = wsUrl.searchParams.get("token");
    const targetsServerOrigin =
      httpUrl.protocol === serverUrl.protocol && httpUrl.host === serverUrl.host;
    if (legacyToken && targetsServerOrigin && !httpUrl.searchParams.has("token")) {
      httpUrl.searchParams.set("token", legacyToken);
    }
    // A shared remote server tells desktops apart by this id (see the server's clientScope.ts).
    const clientId = wsUrl.searchParams.get(REMOTE_CLIENT_ID_PARAM);
    if (clientId && targetsServerOrigin && !httpUrl.searchParams.has(REMOTE_CLIENT_ID_PARAM)) {
      httpUrl.searchParams.set(REMOTE_CLIENT_ID_PARAM, clientId);
    }
    return httpUrl.toString();
  } catch {
    return new URL(rawPath, window.location.origin).toString();
  }
}

export function toAttachmentPreviewUrl(rawUrl: string): string {
  if (rawUrl.startsWith("/")) {
    return resolveWsHttpUrl(rawUrl);
  }
  return rawUrl;
}

function extractAttachmentRoutePath(pathname: string): string | null {
  if (pathname.startsWith("/attachments/")) return pathname;
  const proxyMatch = /^\/api\/remote-ssh\/proxy\/[^/]+(\/attachments\/.+)$/.exec(pathname);
  return proxyMatch?.[1] ?? null;
}

/** True when `previewUrl` points at a server-hosted `/attachments/...` route (not `blob:`/`data:`). */
export function isHostAttachmentPath(previewUrl: string): boolean {
  try {
    const base = typeof window !== "undefined" ? window.location.origin : "http://localhost";
    const { pathname } = new URL(previewUrl, base);
    return extractAttachmentRoutePath(pathname) !== null;
  } catch {
    return false;
  }
}

/**
 * A message image's `previewUrl` is built when the message reaches its store, against this
 * computer's server. A chat on another host keeps its images on that host's server, so the image
 * is fetched from there (its token included); with no live transport the stored URL stays.
 */
export function hostAttachmentPreviewUrl(hostId: HostId, previewUrl: string): string {
  if (hostId === LOCAL_HOST_ID) return previewUrl;
  try {
    const { pathname } = new URL(previewUrl, window.location.origin);
    const attachmentPath = extractAttachmentRoutePath(pathname);
    return attachmentPath ? resolveHostHttpUrl(hostId, attachmentPath) : previewUrl;
  } catch {
    return previewUrl;
  }
}
