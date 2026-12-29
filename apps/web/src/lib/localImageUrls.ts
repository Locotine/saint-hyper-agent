// FILE: localImageUrls.ts
// Purpose: Builds authenticated local-image URLs for markdown image previews and downloads.
// Layer: Web utility
// Exports: local image URL detection and builders
// Depends on: wsHttpUrl (so desktop requests carry the legacy startup token used by attachments)
//             and @saint/shared/localPreviewFiles for the canonical route + extension allowlist.

import {
  LOCAL_IMAGE_ROUTE_PATH,
  SUPPORTED_LOCAL_IMAGE_EXTENSION_REGEX,
} from "@saint/shared/localPreviewFiles";
import { isLocalAbsolutePath, isWindowsAbsolutePath } from "@saint/shared/path";

import type { HostId } from "@saint/shared/hostId";

import { resolveHostHttpUrl, resolveHostHttpUrlOrNull, resolveWsHttpUrl } from "./wsHttpUrl";

function normalizeWindowsDriveSlashPrefix(value: string): string {
  // `new URL("file:///C:/foo.png").pathname` and POSIX-prefixed markdown paths like
  // `![proof](/C:/Users/me/shot.png)` carry a leading slash before the Windows drive letter.
  return /^\/[A-Za-z]:[/\\]/.test(value) ? value.slice(1) : value;
}

function normalizeMarkdownImagePath(src: string): string {
  const trimmed = src.trim();
  if (trimmed.startsWith("file://")) {
    try {
      return normalizeWindowsDriveSlashPrefix(decodeURIComponent(new URL(trimmed).pathname));
    } catch {
      return trimmed;
    }
  }
  try {
    return normalizeWindowsDriveSlashPrefix(decodeURIComponent(trimmed));
  } catch {
    return normalizeWindowsDriveSlashPrefix(trimmed);
  }
}

export function isLocalImageMarkdownSrc(src: string | undefined): src is string {
  if (!src) {
    return false;
  }
  const normalized = normalizeMarkdownImagePath(src);
  if (!SUPPORTED_LOCAL_IMAGE_EXTENSION_REGEX.test(normalized)) {
    return false;
  }
  // Treat Windows-style absolute paths (e.g. `C:\foo\bar.png`) as local images even though
  // their drive prefix would otherwise look like a URI scheme.
  if (isWindowsAbsolutePath(normalized)) {
    return true;
  }
  return (
    normalized.startsWith("/") ||
    normalized.startsWith("./") ||
    normalized.startsWith("../") ||
    !/^[a-z][a-z0-9+.-]*:/i.test(normalized)
  );
}

// Grants must name the same decoded file as the preview HTTP request.
export function localImageAbsolutePath(src: string): string | null {
  const normalized = normalizeMarkdownImagePath(src);
  return isLocalImageMarkdownSrc(src) && isLocalAbsolutePath(normalized) ? normalized : null;
}

export interface LocalImageUrlInput {
  readonly src: string;
  readonly cwd: string | undefined;
  readonly download?: boolean;
  /** Asks for the PDF the server makes of a document the app cannot draw. */
  readonly asPdf?: boolean;
  // Accept an explicit `undefined` (not just absent) so callers can forward an
  // optional `previewGrant: string | null | undefined` straight through under
  // exactOptionalPropertyTypes. Internally falsy grants are simply omitted below.
  readonly grant?: string | null | undefined;
  /** Changes the preview URL so an explicit reload bypasses browser caching. */
  readonly cacheKey?: string | number | undefined;
  /** A remote host's chat reads files from that host's server; omitted means this computer. */
  readonly hostId?: HostId | undefined;
}

function buildLocalImagePath(input: LocalImageUrlInput): string {
  const params = new URLSearchParams({ path: normalizeMarkdownImagePath(input.src) });
  if (input.cwd) {
    params.set("cwd", input.cwd);
  }
  if (input.grant) {
    params.set("grant", input.grant);
  }
  if (input.cacheKey !== undefined) {
    params.set("v", String(input.cacheKey));
  }
  if (input.asPdf) {
    params.set("as", "pdf");
  }
  if (input.download) {
    params.set("download", "1");
  }
  return `${LOCAL_IMAGE_ROUTE_PATH}?${params.toString()}`;
}

export function buildLocalImageUrlOrNull(input: LocalImageUrlInput): string | null {
  const path = buildLocalImagePath(input);
  return input.hostId ? resolveHostHttpUrlOrNull(input.hostId, path) : resolveWsHttpUrl(path);
}

export function buildLocalImageUrl(input: LocalImageUrlInput): string {
  // Always route through the WS-derived HTTP origin so desktop builds (custom protocol)
  // include the same legacy startup token attachments already use; in web/dev (where
  // the page and server share an origin) this falls back to the same relative path.
  const path = buildLocalImagePath(input);
  return input.hostId ? resolveHostHttpUrl(input.hostId, path) : resolveWsHttpUrl(path);
}

export function localImageFileName(src: string): string {
  const normalized = normalizeMarkdownImagePath(src);
  const slash = Math.max(normalized.lastIndexOf("/"), normalized.lastIndexOf("\\"));
  return slash >= 0 ? normalized.slice(slash + 1) : normalized;
}
