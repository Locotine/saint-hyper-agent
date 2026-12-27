// FILE: LocalImagePreview.tsx
// Purpose: Shared local-image loading state and error card, plus the panel
//          preview surface used by editor file and diff views.
// Layer: Web UI primitive
// Exports: useLocalImagePreview, LocalImageErrorCard, LocalImagePreview
// Notes: Pure UI; image URL building lives in `~/lib/localImageUrls`. The chat
//        markdown variant (`GeneratedMarkdownImage`) composes the same hook and
//        error card with its own inline frame/overlay rendering.

import { type ImgHTMLAttributes, type MouseEvent, useState, useSyncExternalStore } from "react";
import { LOCAL_HOST_ID, type HostId } from "@saint/shared/hostId";
import { isWorkspaceRelativePathSafe } from "@saint/shared/path";

import { useRemoteHostAlias } from "~/hooks/useRemoteSshState";
import { hostConnections } from "~/hosts/hostConnectionRegistry";
import { useHostId } from "~/hosts/hostScope";

import { downloadUrlAsBlob } from "~/lib/browserDownload";
import { recallImageSize, rememberImageSize, type ImageSize } from "~/lib/imageSizeMemory";
import { DownloadIcon, Loader2Icon, ServerIcon, TriangleAlertIcon } from "~/lib/icons";
import { buildLocalImageUrlOrNull, localImageFileName } from "~/lib/localImageUrls";
import { cn } from "~/lib/utils";
import { downloadWorkspaceFiles } from "~/lib/workspaceDownload";
import { toastManager } from "./ui/toast";

export function useHostExplicitUrl(hostId: HostId): string | null {
  return useSyncExternalStore(
    hostConnections.subscribe,
    () => (hostId === LOCAL_HOST_ID ? null : (hostConnections.peek(hostId)?.explicitUrl ?? null)),
    () => null,
  );
}

export type LocalImagePreviewStatus = "loading" | "ready" | "error" | "offline";

type LocalImagePreviewImgProps = Pick<
  ImgHTMLAttributes<HTMLImageElement>,
  "src" | "loading" | "decoding" | "draggable" | "onLoad" | "onError"
>;

export interface LocalImagePreviewState {
  previewUrl: string;
  downloadUrl: string;
  fileName: string;
  /** Value for `<a download>`: it needs a string, and an empty string still
      hints the browser to download instead of navigating. */
  downloadName: string;
  status: LocalImagePreviewStatus;
  /** Set before the image loads when this session has already loaded it. */
  knownSize: ImageSize | null;
  imgProps: LocalImagePreviewImgProps;
}

export function useLocalImagePreview(input: {
  src: string;
  cwd: string | null | undefined;
  previewGrant?: string | null | undefined;
  cacheKey?: string | number | undefined;
  onPreviewReady?: (() => void) | undefined;
  onPreviewError?: (() => void) | undefined;
}): LocalImagePreviewState {
  const { src, cwd, previewGrant } = input;
  const hostId = useHostId();
  // Subscribe to host connection changes so cached offline remote images re-resolve and load
  // automatically as soon as the host reconnects.
  const hostExplicitUrl = useHostExplicitUrl(hostId);
  void hostExplicitUrl;
  const rawPreviewUrl = buildLocalImageUrlOrNull({
    src,
    cwd: cwd ?? undefined,
    grant: previewGrant,
    cacheKey: input.cacheKey,
    hostId,
  });
  const rawDownloadUrl = buildLocalImageUrlOrNull({
    src,
    cwd: cwd ?? undefined,
    download: true,
    grant: previewGrant,
    hostId,
  });
  const previewUrl = rawPreviewUrl ?? "";
  const downloadUrl = rawDownloadUrl ?? "";
  const fileName = localImageFileName(src);
  // Without the grant: it changes per visit, the picture does not.
  const sizeKey = JSON.stringify([hostId, src, cwd ?? null, input.cacheKey ?? null]);
  const isOfflineRemote = hostId !== LOCAL_HOST_ID && hostExplicitUrl === null;
  const initialStatus: LocalImagePreviewStatus = previewUrl
    ? "loading"
    : isOfflineRemote
      ? "offline"
      : "error";
  // A generation distinguishes separate visits to the same URL. This keeps an
  // A -> B -> A transition from reviving A's old error branch (which contains
  // no <img> and therefore cannot retry), and rejects stale image events.
  const [storedLoad, setStoredLoad] = useState<{
    url: string;
    generation: number;
    status: LocalImagePreviewStatus;
  }>(() => ({ url: previewUrl, generation: 0, status: initialStatus }));
  const load =
    storedLoad.url === previewUrl
      ? storedLoad
      : { url: previewUrl, generation: storedLoad.generation + 1, status: initialStatus };
  if (load !== storedLoad) {
    setStoredLoad(load);
  }

  const settleLoad = (status: Exclude<LocalImagePreviewStatus, "loading">) => {
    setStoredLoad((current) =>
      current.url === previewUrl && current.generation === load.generation
        ? { ...current, status }
        : current,
    );
  };

  const imgProps: LocalImagePreviewImgProps = {
    src: previewUrl || undefined,
    loading: "lazy",
    decoding: "async",
    draggable: false,
    onLoad: (event) => {
      rememberImageSize(sizeKey, event.currentTarget);
      settleLoad("ready");
      input.onPreviewReady?.();
    },
    onError: () => {
      settleLoad("error");
      input.onPreviewError?.();
    },
  };

  return {
    previewUrl,
    downloadUrl,
    fileName,
    downloadName: fileName || "",
    status: load.status,
    knownSize: recallImageSize(sizeKey),
    imgProps,
  };
}

// Handles local-image downloads imperatively so failed API responses surface as
// toasts instead of replacing the whole desktop window with a 404 page.
export function useLocalImageDownloadClick(input: {
  downloadUrl: string;
  downloadName: string;
  errorTitle?: string | undefined;
  resolveDownloadUrl?: (() => Promise<string>) | undefined;
  remoteWorkspaceTarget?:
    | {
        readonly hostId: HostId;
        readonly hostAlias: string | null;
        readonly cwd: string | null | undefined;
        readonly relativePath: string;
      }
    | undefined;
}) {
  return (event: MouseEvent<HTMLElement>) => {
    event.preventDefault();
    event.stopPropagation();
    void Promise.resolve()
      .then(async () => {
        const remote = input.remoteWorkspaceTarget;
        if (
          remote &&
          remote.hostId !== LOCAL_HOST_ID &&
          remote.hostAlias &&
          remote.cwd &&
          isWorkspaceRelativePathSafe(remote.relativePath) &&
          typeof window !== "undefined" &&
          typeof window.desktopBridge?.remoteSsh?.downloadFiles === "function"
        ) {
          const result = await downloadWorkspaceFiles({
            host: remote.hostAlias,
            hostId: remote.hostId,
            cwd: remote.cwd,
            entries: [{ path: remote.relativePath, kind: "file" }],
          });
          const firstFailure = result?.failures[0];
          if (firstFailure) {
            throw new Error(firstFailure.message);
          }
          return;
        }
        const url = input.resolveDownloadUrl ? await input.resolveDownloadUrl() : input.downloadUrl;
        if (!url) {
          throw new Error("This host is not connected.");
        }
        await downloadUrlAsBlob({ url, filename: input.downloadName });
      })
      .catch((error: unknown) => {
        toastManager.add({
          type: "error",
          title: input.errorTitle ?? "Could not download image",
          description:
            error instanceof Error ? error.message : "The file may have moved or be unavailable.",
        });
      });
  };
}

// Span-only markup so the card stays valid inside markdown paragraphs.
export function LocalImageOfflineCard(props: { className?: string | undefined }) {
  return (
    <span className={cn("local-image-error", props.className)} data-status="offline">
      <span className="local-image-error__icon" aria-hidden="true">
        <ServerIcon className="size-4" />
      </span>
      <span className="local-image-error__body">
        <span className="local-image-error__title">Host offline</span>
        <span className="local-image-error__subtitle">Connect host to view image</span>
      </span>
    </span>
  );
}

// Span-only markup so the card stays valid inside markdown paragraphs.
export function LocalImageErrorCard(props: {
  downloadUrl: string;
  /** `downloadName` from useLocalImagePreview. */
  downloadName: string;
  className?: string | undefined;
  downloadAriaLabel?: string;
  onDownloadClick?: ((event: MouseEvent<HTMLElement>) => void) | undefined;
}) {
  return (
    <span className={cn("local-image-error", props.className)}>
      <span className="local-image-error__icon" aria-hidden="true">
        <TriangleAlertIcon className="size-4" />
      </span>
      <span className="local-image-error__body">
        <span className="local-image-error__title">Couldn’t open this image</span>
        <span className="local-image-error__subtitle">
          The file may have moved or be unavailable.
        </span>
      </span>
      <a
        href={props.downloadUrl}
        download={props.downloadName}
        onClick={props.onDownloadClick}
        className="local-image-error__action"
        aria-label={props.downloadAriaLabel ?? "Download image"}
      >
        <DownloadIcon className="size-3.5" aria-hidden="true" />
        <span>Download</span>
      </a>
    </span>
  );
}

export function LocalImagePreview(props: {
  src: string;
  cwd: string | null | undefined;
  previewGrant?: string | null | undefined;
  cacheKey?: string | number | undefined;
  alt: string;
  className?: string;
  imageClassName?: string;
  onPreviewReady?: (() => void) | undefined;
  onPreviewError?: (() => void) | undefined;
}) {
  const hostId = useHostId();
  const hostAlias = useRemoteHostAlias(hostId);
  const { downloadUrl, downloadName, status, imgProps } = useLocalImagePreview({
    src: props.src,
    cwd: props.cwd,
    previewGrant: props.previewGrant,
    cacheKey: props.cacheKey,
    onPreviewReady: props.onPreviewReady,
    onPreviewError: props.onPreviewError,
  });
  const handleDownloadClick = useLocalImageDownloadClick({
    downloadUrl,
    downloadName,
    remoteWorkspaceTarget: {
      hostId,
      hostAlias,
      cwd: props.cwd,
      relativePath: props.src,
    },
  });

  if (status === "offline") {
    return <LocalImageOfflineCard className={props.className} />;
  }

  if (status === "error") {
    return (
      <LocalImageErrorCard
        downloadUrl={downloadUrl}
        downloadName={downloadName}
        className={props.className}
        onDownloadClick={handleDownloadClick}
      />
    );
  }

  return (
    <div className={cn("local-image-preview", props.className)} data-status={status}>
      {status === "loading" ? (
        <span className="local-image-preview__skeleton" aria-hidden="true">
          <Loader2Icon className="size-4 animate-spin opacity-60" />
        </span>
      ) : null}
      <img
        {...imgProps}
        alt={props.alt}
        className={cn("local-image-preview__img", props.imageClassName)}
      />
      <a
        href={downloadUrl}
        download={downloadName}
        onClick={handleDownloadClick}
        className="local-image-preview__download"
        aria-label="Download image"
        title="Download"
      >
        <DownloadIcon className="size-3.5" aria-hidden="true" />
      </a>
    </div>
  );
}
