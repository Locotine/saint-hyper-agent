// FILE: LocalVideoPreview.tsx
// Purpose: Shared local/remote video preview surface for workspace and scratch
//          video files streamed over the /api/local-image HTTP Range route.
// Layer: Web UI primitive
// Exports: LocalVideoPreview

import { useState } from "react";
import { LOCAL_HOST_ID } from "@saint/shared/hostId";

import { useRemoteHostAlias } from "~/hooks/useRemoteSshState";
import { useHostId } from "~/hosts/hostScope";
import { DownloadIcon, Loader2Icon, ServerIcon, TriangleAlertIcon } from "~/lib/icons";
import { buildLocalImageUrlOrNull, localImageFileName } from "~/lib/localImageUrls";
import { cn } from "~/lib/utils";
import { useHostExplicitUrl, useLocalImageDownloadClick } from "./LocalImagePreview";

type LocalVideoPreviewStatus = "loading" | "ready" | "error" | "offline";

export function LocalVideoPreview(props: {
  src: string;
  cwd: string | null | undefined;
  previewGrant?: string | null | undefined;
  cacheKey?: string | number | undefined;
  title?: string | undefined;
  className?: string | undefined;
  videoClassName?: string | undefined;
  onPreviewReady?: (() => void) | undefined;
  onPreviewError?: (() => void) | undefined;
}) {
  const hostId = useHostId();
  const hostAlias = useRemoteHostAlias(hostId);
  // Subscribe to host connection changes so offline remote videos load automatically on reconnect.
  const hostExplicitUrl = useHostExplicitUrl(hostId);
  const rawPreviewUrl = buildLocalImageUrlOrNull({
    src: props.src,
    cwd: props.cwd ?? undefined,
    grant: props.previewGrant,
    cacheKey: props.cacheKey,
    hostId,
  });
  const rawDownloadUrl = buildLocalImageUrlOrNull({
    src: props.src,
    cwd: props.cwd ?? undefined,
    download: true,
    grant: props.previewGrant,
    hostId,
  });
  const previewUrl = rawPreviewUrl ?? "";
  const downloadUrl = rawDownloadUrl ?? "";
  const fileName = localImageFileName(props.src);
  const downloadName = fileName || "";
  const isOfflineRemote = hostId !== LOCAL_HOST_ID && hostExplicitUrl === null;
  const initialStatus: LocalVideoPreviewStatus = previewUrl
    ? "loading"
    : isOfflineRemote
      ? "offline"
      : "error";

  const [storedLoad, setStoredLoad] = useState<{
    url: string;
    generation: number;
    status: LocalVideoPreviewStatus;
  }>(() => ({ url: previewUrl, generation: 0, status: initialStatus }));
  const load =
    storedLoad.url === previewUrl
      ? storedLoad
      : { url: previewUrl, generation: storedLoad.generation + 1, status: initialStatus };
  if (load !== storedLoad) {
    setStoredLoad(load);
  }

  const settleLoad = (status: Exclude<LocalVideoPreviewStatus, "loading">) => {
    setStoredLoad((current) =>
      current.url === previewUrl && current.generation === load.generation
        ? { ...current, status }
        : current,
    );
  };

  const handleDownloadClick = useLocalImageDownloadClick({
    downloadUrl,
    downloadName,
    errorTitle: "Could not download video",
    remoteWorkspaceTarget: {
      hostId,
      hostAlias,
      cwd: props.cwd,
      relativePath: props.src,
    },
  });

  if (load.status === "offline") {
    return (
      <span className={cn("local-image-error", props.className)} data-status="offline">
        <span className="local-image-error__icon" aria-hidden="true">
          <ServerIcon className="size-4" />
        </span>
        <span className="local-image-error__body">
          <span className="local-image-error__title">Host offline</span>
          <span className="local-image-error__subtitle">Connect host to view video</span>
        </span>
      </span>
    );
  }

  if (load.status === "error") {
    return (
      <span className={cn("local-image-error", props.className)} data-status="error">
        <span className="local-image-error__icon" aria-hidden="true">
          <TriangleAlertIcon className="size-4" />
        </span>
        <span className="local-image-error__body">
          <span className="local-image-error__title">Couldn’t play this video</span>
          <span className="local-image-error__subtitle">
            The file may be unavailable or use an unsupported codec.
          </span>
        </span>
        <a
          href={downloadUrl}
          download={downloadName}
          onClick={handleDownloadClick}
          className="local-image-error__action"
          aria-label="Download video"
        >
          <DownloadIcon className="size-3.5" aria-hidden="true" />
          <span>Download</span>
        </a>
      </span>
    );
  }

  return (
    <div
      className={cn("local-image-preview local-video-preview", props.className)}
      data-status={load.status}
    >
      {load.status === "loading" ? (
        <span className="local-image-preview__skeleton" aria-hidden="true">
          <Loader2Icon className="size-4 animate-spin opacity-60" />
        </span>
      ) : null}
      <video
        key={previewUrl}
        src={previewUrl || undefined}
        controls
        playsInline
        preload="metadata"
        aria-label={props.title ?? (fileName || "Video preview")}
        className={cn("local-video-preview__video", props.videoClassName)}
        onLoadedMetadata={() => {
          settleLoad("ready");
          props.onPreviewReady?.();
        }}
        onCanPlay={() => {
          settleLoad("ready");
          props.onPreviewReady?.();
        }}
        onError={() => {
          settleLoad("error");
          props.onPreviewError?.();
        }}
      />
      <a
        href={downloadUrl}
        download={downloadName}
        onClick={handleDownloadClick}
        className="local-image-preview__download"
        aria-label="Download video"
        title="Download"
      >
        <DownloadIcon className="size-3.5" aria-hidden="true" />
      </a>
    </div>
  );
}
