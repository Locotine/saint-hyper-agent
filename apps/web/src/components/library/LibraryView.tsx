// FILE: LibraryView.tsx
// Purpose: The Library page: pictures, PDFs and files that people attached or agents made, from
//          every chat on this computer, with a way back to the chat each came from.
// Layer: Web library view
// Exports: LibraryView

import type { FileLibraryItem, FileLibraryKind } from "@saint/contracts";
import { formatBytes } from "@saint/shared/formatBytes";
import { useDebouncedValue } from "@tanstack/react-pacer";
import { useInfiniteQuery } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { type MouseEvent, useEffect, useRef, useState } from "react";

import { FileEntryIcon } from "~/components/chat/FileEntryIcon";
import { ExpandedImageOverlay } from "~/components/chat/ExpandedImageOverlay";
import { buildExpandedImagePreview } from "~/components/chat/ExpandedImagePreview";
import { useExpandedImagePreview } from "~/components/chat/useExpandedImagePreview";
import { FilterPillGroup } from "~/components/FilterPillGroup";
import { PdfFilePreview } from "~/components/PdfFilePreview";
import { RouteInsetSurface } from "~/components/RouteInsetSurface";
import { RouteSurface, RouteSurfaceHeader } from "~/components/RouteSurface";
import { Button } from "~/components/ui/button";
import { Dialog, DialogHeader, DialogPopup, DialogTitle } from "~/components/ui/dialog";
import { SearchInput } from "~/components/ui/search-input";
import { Skeleton } from "~/components/ui/skeleton";
import { toastManager } from "~/components/ui/toast";
import {
  getRevealInFolderLabel,
  showFileReferenceContextMenu,
} from "~/lib/fileReferenceContextMenu";
import { downloadUrlAsBlob } from "~/lib/browserDownload";
import { formatRelativeTime } from "~/lib/relativeTime";
import { cn, getNavigatorPlatform } from "~/lib/utils";
import { downloadWorkspaceFiles, parentWorkspaceRoot } from "~/lib/workspaceDownload";
import { toAttachmentPreviewUrl } from "~/lib/wsHttpUrl";
import { ensureLocalNativeApi } from "~/nativeApi";
import { attachmentPreviewRoutePath } from "~/storeNormalization";
import { ELEVATED_HOVER_SURFACE_CLASS_NAME } from "~/surfaceStyles";
import { libraryFilesQueryOptions, uniqueLibraryItems, useLibraryFileUrl } from "./libraryQueries";

const KIND_OPTIONS: ReadonlyArray<{ value: FileLibraryKind | "all"; label: string }> = [
  { value: "all", label: "All" },
  { value: "image", label: "Images" },
  { value: "pdf", label: "PDFs" },
  { value: "file", label: "Files" },
];

const GRID_CLASS_NAME = "grid grid-cols-[repeat(auto-fill,minmax(11rem,1fr))] gap-x-4 gap-y-5";

function LibraryImage({
  item,
  onReady,
}: {
  readonly item: FileLibraryItem;
  readonly onReady: (url: string) => void;
}) {
  const { url, failed, onError } = useLibraryFileUrl(item);
  if (failed) return <LibraryFileGlyph item={item} />;
  if (!url) return <Skeleton className="size-full rounded-none" />;
  return (
    <img
      key={url}
      src={url}
      alt=""
      loading="lazy"
      decoding="async"
      draggable={false}
      className="size-full object-cover"
      onLoad={() => onReady(url)}
      onError={onError}
    />
  );
}

function LibraryFileGlyph({ item }: { readonly item: FileLibraryItem }) {
  return <FileEntryIcon pathValue={item.name} mimeType="" kind="file" className="size-8" />;
}

function LibraryCard({
  item,
  actionLabel,
  onOpen,
  onOpenChat,
  onImageReady,
}: {
  readonly item: FileLibraryItem;
  readonly actionLabel: string;
  readonly onOpen: () => void;
  readonly onOpenChat: () => void;
  readonly onImageReady: (url: string) => void;
}) {
  const openMenu = (event: MouseEvent) => {
    if (!item.path) return;
    event.preventDefault();
    void showFileReferenceContextMenu({
      path: item.path,
      revealPath: item.path,
      position: { x: event.clientX, y: event.clientY },
      onReferenceInChat: undefined,
    });
  };
  const chatTitle = item.threadTitle || "Untitled chat";
  return (
    <li className="flex min-w-0 flex-col gap-1.5" onContextMenu={openMenu}>
      <button
        type="button"
        aria-label={`${actionLabel}: ${item.name}`}
        title={actionLabel}
        onClick={onOpen}
        className={cn(
          "flex aspect-[4/3] w-full items-center justify-center overflow-hidden rounded-lg border border-[color:var(--color-border)]",
          ELEVATED_HOVER_SURFACE_CLASS_NAME,
        )}
      >
        {item.kind === "image" ? (
          <LibraryImage item={item} onReady={onImageReady} />
        ) : (
          <LibraryFileGlyph item={item} />
        )}
      </button>
      <div className="flex min-w-0 flex-col px-0.5">
        <span className="truncate text-ui text-foreground" title={item.path ?? item.name}>
          {item.name}
        </span>
        <button
          type="button"
          aria-label={`Open chat: ${chatTitle}`}
          title={`Open chat: ${chatTitle}`}
          onClick={onOpenChat}
          className="truncate text-left text-ui-sm text-muted-foreground hover:text-foreground"
        >
          {chatTitle}
        </button>
        <span className="truncate text-ui-sm tabular-nums text-muted-foreground">
          {formatRelativeTime(item.createdAt)} · {formatBytes(item.sizeBytes)}
        </span>
      </div>
    </li>
  );
}

/** Saves the file on the device that shows the page. */
async function downloadLibraryFile(item: FileLibraryItem): Promise<void> {
  if (item.attachmentId) {
    const url = toAttachmentPreviewUrl(attachmentPreviewRoutePath(item.attachmentId));
    await downloadUrlAsBlob({ url, filename: item.name });
    return;
  }
  const cwd = item.path ? parentWorkspaceRoot(item.path) : null;
  if (!item.path || !cwd) throw new Error("This file has no folder to download it from.");
  const path = item.path.slice(
    Math.max(item.path.lastIndexOf("/"), item.path.lastIndexOf("\\")) + 1,
  );
  const result = await downloadWorkspaceFiles({ cwd, entries: [{ path, kind: "file" }] });
  const failure = result?.failures[0];
  if (failure) throw new Error(failure.message);
}

function LibraryPdfDialog({
  item,
  onClose,
}: {
  readonly item: FileLibraryItem;
  readonly onClose: () => void;
}) {
  const { url, onError } = useLibraryFileUrl(item);
  return (
    <Dialog open onOpenChange={(open) => !open && onClose()}>
      <DialogPopup className="h-[85vh] max-w-5xl">
        <DialogHeader className="pr-12">
          <DialogTitle className="truncate">{item.name}</DialogTitle>
        </DialogHeader>
        {url ? (
          <PdfFilePreview
            filePath={item.path ?? item.name}
            cwd={item.folder}
            previewUrl={url}
            openInTarget={item.path ?? null}
            onPreviewError={onError}
          />
        ) : (
          <Skeleton className="min-h-0 flex-1 rounded-none" />
        )}
      </DialogPopup>
    </Dialog>
  );
}

export function LibraryView() {
  const navigate = useNavigate();
  const [kind, setKind] = useState<FileLibraryKind | "all">("all");
  const [search, setSearch] = useState("");
  const [debouncedSearch] = useDebouncedValue(search.trim(), { wait: 200 });
  const query = useInfiniteQuery(
    libraryFilesQueryOptions(kind === "all" ? null : kind, debouncedSearch),
  );
  const items = uniqueLibraryItems(query.data?.pages);
  const [openPdf, setOpenPdf] = useState<FileLibraryItem | null>(null);
  const { expandedImage, setExpandedImage, closeExpandedImage, navigateExpandedImage } =
    useExpandedImagePreview();
  // Only pictures that loaded can be stepped through.
  const readyImages = useRef(new Map<string, string>());

  // The server reads a bounded part of the history at a time, which can hold no match.
  const { hasNextPage, isFetching, isError, fetchNextPage } = query;
  const isLookingOn = items.length === 0 && hasNextPage && !isError;
  useEffect(() => {
    if (isLookingOn && !isFetching) void fetchNextPage();
  }, [fetchNextPage, isFetching, isLookingOn]);

  const openChat = (item: FileLibraryItem) =>
    void navigate({ to: "/$threadId", params: { threadId: item.threadId } });

  const canReveal = Boolean(window.desktopBridge);
  const actionLabel = (item: FileLibraryItem) => {
    if (item.kind !== "file") return "Open";
    if (!canReveal) return "Download";
    return item.path ? getRevealInFolderLabel(getNavigatorPlatform()) : "Open chat";
  };
  const open = (item: FileLibraryItem) => {
    if (item.kind === "pdf") {
      setOpenPdf(item);
    } else if (item.kind === "image") {
      const images = items.flatMap((other) => {
        const previewUrl = readyImages.current.get(other.id);
        return previewUrl ? [{ id: other.id, name: other.name, previewUrl }] : [];
      });
      const preview = buildExpandedImagePreview(images, item.id);
      if (preview) setExpandedImage(preview);
    } else if (item.path && canReveal) {
      ensureLocalNativeApi()
        .shell.showInFolder(item.path)
        .catch((error: unknown) =>
          toastManager.add({
            type: "error",
            title: "Unable to reveal file",
            description: error instanceof Error ? error.message : String(error),
          }),
        );
    } else if (!canReveal) {
      downloadLibraryFile(item).catch((error: unknown) =>
        toastManager.add({
          type: "error",
          title: `Could not download ${item.name}`,
          description: error instanceof Error ? error.message : String(error),
        }),
      );
    } else {
      openChat(item);
    }
  };

  const isLoading = query.isPending || isLookingOn;
  return (
    <RouteInsetSurface>
      <RouteSurface>
        <RouteSurfaceHeader />
        <div className="min-h-0 flex-1 overflow-y-auto">
          <div className="mx-auto flex w-full max-w-[72rem] flex-col gap-6 px-6 pt-10 pb-20">
            <header className="flex flex-col gap-1">
              <h1 className="text-2xl font-semibold tracking-tight text-foreground">Library</h1>
              <p className="text-ui text-muted-foreground">
                Images, PDFs and files from every chat on this computer.
              </p>
            </header>
            <div className="flex flex-wrap items-center justify-between gap-3">
              <FilterPillGroup
                ariaLabel="File type"
                value={kind}
                options={KIND_OPTIONS}
                onChange={setKind}
              />
              <div className="w-full sm:w-64">
                <SearchInput
                  aria-label="Search files"
                  placeholder="Search files and chats"
                  value={search}
                  onChange={(event) => setSearch(event.target.value)}
                />
              </div>
            </div>

            {items.length > 0 ? (
              <ul aria-label="Files" className={GRID_CLASS_NAME}>
                {items.map((item) => (
                  <LibraryCard
                    key={item.id}
                    item={item}
                    actionLabel={actionLabel(item)}
                    onOpen={() => open(item)}
                    onOpenChat={() => openChat(item)}
                    onImageReady={(url) => readyImages.current.set(item.id, url)}
                  />
                ))}
              </ul>
            ) : isLoading ? (
              <div role="status" aria-label="Loading files" className={GRID_CLASS_NAME}>
                {Array.from({ length: 8 }, (_, index) => (
                  <Skeleton key={index} className="aspect-[4/3] w-full rounded-lg" />
                ))}
              </div>
            ) : isError ? null : (
              <p className="text-ui text-muted-foreground">
                {debouncedSearch || kind !== "all"
                  ? "No files match."
                  : "Nothing here yet. Files you attach and files agents link to in their replies show up here."}
              </p>
            )}

            {isError ? (
              <p role="alert" className="text-ui text-destructive">
                Couldn't read the files: {query.error?.message}
              </p>
            ) : null}
            {isError || (hasNextPage && items.length > 0) ? (
              <Button
                size="sm"
                variant="ghost"
                className="self-center"
                disabled={isFetching}
                onClick={() => void (hasNextPage ? fetchNextPage() : query.refetch())}
              >
                {isFetching ? "Loading..." : isError ? "Try again" : "Show more"}
              </Button>
            ) : null}
          </div>
        </div>
      </RouteSurface>
      {openPdf ? (
        <LibraryPdfDialog key={openPdf.id} item={openPdf} onClose={() => setOpenPdf(null)} />
      ) : null}
      <ExpandedImageOverlay
        expandedImage={expandedImage}
        onClose={closeExpandedImage}
        onNavigate={navigateExpandedImage}
      />
    </RouteInsetSurface>
  );
}
