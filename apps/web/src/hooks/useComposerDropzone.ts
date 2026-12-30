// FILE: useComposerDropzone.ts
// Purpose: Share composer paste/drop handling for image attachments and file references.
// Layer: Web composer hook
// Exports: useComposerDropzone

import { useEffect, useRef, type ClipboardEvent, type DragEvent } from "react";

import { CHAT_FILE_REFERENCE_DRAG_TYPE } from "~/lib/chatReferences";
import { isDroppedComposerDirectory, splitDroppedComposerFiles } from "~/lib/composerDropPaths";
import { readDesktopClipboardImageFile } from "~/lib/desktopClipboard";
import { parseBareComposerLink } from "~/lib/linkChips";

export interface ComposerDropzoneFileSplit {
  readonly imageFiles: File[];
  readonly genericFiles: File[];
}

export function collectComposerClipboardFiles(
  clipboardData: Pick<DataTransfer, "files" | "items">,
): File[] {
  const files = Array.from(clipboardData.files);
  const seen = new Set(files.map(fileIdentity));
  for (const item of Array.from(clipboardData.items)) {
    if (item.kind !== "file") continue;
    try {
      const file = item.getAsFile();
      if (!file || seen.has(fileIdentity(file))) continue;
      files.push(file);
      seen.add(fileIdentity(file));
    } catch {
      continue;
    }
  }
  return files;
}

function fileIdentity(file: File): string {
  return `${file.name}\0${file.size}\0${file.type}\0${file.lastModified}`;
}

export function splitComposerDropzoneFiles(files: Iterable<File>): ComposerDropzoneFileSplit {
  const imageFiles: File[] = [];
  const genericFiles: File[] = [];
  for (const file of files) {
    if (file.type.startsWith("image/")) {
      imageFiles.push(file);
    } else {
      genericFiles.push(file);
    }
  }
  return { imageFiles, genericFiles };
}

export type ComposerDropzoneGenericFileMode = "accept" | "reject" | "fallthrough";

export function shouldHandleComposerDropzoneFiles(
  files: ComposerDropzoneFileSplit,
  genericFiles: ComposerDropzoneGenericFileMode,
): boolean {
  if (files.imageFiles.length > 0) {
    return true;
  }
  if (files.genericFiles.length > 0) {
    return genericFiles !== "fallthrough";
  }
  return false;
}

const CLIPBOARD_IMAGE_FILE_URI_PATTERN =
  /^file:\/\/.+\.(?:png|jpe?g|gif|webp|bmp|avif|tiff?)(?:[?#].*)?$/i;

function isClipboardImageFileUriList(rawUriList: string): boolean {
  const uris = rawUriList
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0 && !line.startsWith("#"));
  return uris.length > 0 && uris.every((uri) => CLIPBOARD_IMAGE_FILE_URI_PATTERN.test(uri));
}

export function isPlainTextEmptyOrSingleLink(plainText: string): boolean {
  const trimmed = plainText.trim();
  if (trimmed.length === 0) return true;
  if (parseBareComposerLink(trimmed) !== null) return true;
  return CLIPBOARD_IMAGE_FILE_URI_PATTERN.test(trimmed);
}

/**
 * True only when `text/html` is a standalone image fragment (browser "Copy Image": `<img>`
 * optionally wrapped in `<html>/<body>/<!--StartFragment-->` with no anchor link wrapper and
 * no visible text). Rich copied links/cards (e.g. `<a href="..."><img ...>owner/repo</a>`)
 * return false so link pastes are never hijacked as image pastes.
 */
function isStandaloneClipboardImageHtml(rawHtml: string): boolean {
  if (!/<img\b/i.test(rawHtml)) {
    return false;
  }
  if (/<a\b/i.test(rawHtml)) {
    return false;
  }
  const visibleText = rawHtml
    .replace(/<!--[\s\S]*?-->/g, "")
    .replace(/<style\b[\s\S]*?<\/style>/gi, "")
    .replace(/<script\b[\s\S]*?<\/script>/gi, "")
    .replace(/<[^>]+>/g, "")
    .replace(/&nbsp;/gi, " ")
    .trim();
  return visibleText.length === 0;
}

/**
 * True when `clipboardData` carries an explicit image signal (even when WebKitGTK omits
 * `clipboardData.files`), such as browser "Copy Image" (`image/*` or standalone `<img` HTML
 * alongside a companion image URL) or a local image file URI.
 */
export function hasExplicitClipboardImageSignal(
  clipboardData: Pick<DataTransfer, "getData" | "types">,
): boolean {
  const types = Array.from(clipboardData.types).map((type) => type.toLowerCase());
  if (types.some((type) => type.startsWith("image/")) || types.includes("files")) {
    return true;
  }
  const plainText = clipboardData.getData("text/plain");
  if (!isPlainTextEmptyOrSingleLink(plainText)) {
    return false;
  }
  const html = clipboardData.getData("text/html");
  if (isStandaloneClipboardImageHtml(html)) {
    return true;
  }
  const uriList = clipboardData.getData("text/uri-list");
  return isClipboardImageFileUriList(uriList);
}

export function shouldProbeDesktopClipboardImage(
  clipboardData: Pick<DataTransfer, "getData" | "types">,
): boolean {
  if (hasExplicitClipboardImageSignal(clipboardData)) {
    return true;
  }
  const hasTextOrUriPayload =
    clipboardData.getData("text/plain") !== "" ||
    clipboardData.getData("text/uri-list") !== "" ||
    clipboardData.getData("text/html") !== "" ||
    Array.from(clipboardData.types).some((type) => type.startsWith("text/"));
  return !hasTextOrUriPayload;
}

export function shouldBlockDisabledComposerDropzoneTransfer(
  disabled: boolean,
  types: readonly string[],
): boolean {
  return disabled && (types.includes(CHAT_FILE_REFERENCE_DRAG_TYPE) || types.includes("Files"));
}

function shouldResetComposerDropzoneAfterUnhandledFileDrop(
  files: ComposerDropzoneFileSplit,
  genericFiles: ComposerDropzoneGenericFileMode,
): boolean {
  return !shouldHandleComposerDropzoneFiles(files, genericFiles);
}

export function shouldPreventDefaultForUnhandledFileDrop(
  files: ComposerDropzoneFileSplit,
  genericFiles: ComposerDropzoneGenericFileMode,
): boolean {
  return (
    shouldResetComposerDropzoneAfterUnhandledFileDrop(files, genericFiles) &&
    genericFiles !== "fallthrough"
  );
}

function hasContainsMethod(value: unknown): value is { contains: (target: unknown) => boolean } {
  return (
    typeof value === "object" &&
    value !== null &&
    "contains" in value &&
    typeof (value as { contains?: unknown }).contains === "function"
  );
}

// Drag events bubble through every child under the bound dropzone. Treat only
// transitions across the dropzone boundary as state changes.
export function isComposerDropzoneInternalDragTransition(
  currentTarget: unknown,
  relatedTarget: unknown,
): boolean {
  if (!relatedTarget || !hasContainsMethod(currentTarget)) {
    return false;
  }
  try {
    return currentTarget.contains(relatedTarget);
  } catch {
    return false;
  }
}

function isComposerHandledDragForMode(
  dataTransfer: DataTransfer,
  genericFiles: ComposerDropzoneGenericFileMode,
): boolean {
  if (dataTransfer.types.includes(CHAT_FILE_REFERENCE_DRAG_TYPE)) {
    return true;
  }
  if (!dataTransfer.types.includes("Files")) {
    return false;
  }
  if (genericFiles !== "fallthrough") {
    return true;
  }
  const items = Array.from(dataTransfer.items);
  if (items.length === 0) {
    return true;
  }
  return items.some(
    (item) =>
      item.kind === "file" && (item.type.startsWith("image/") || isDroppedComposerDirectory(item)),
  );
}

export function useComposerDropzone(input: {
  readonly disabled?: boolean;
  readonly addImages: (files: readonly File[]) => void;
  readonly fileSupport:
    | {
        readonly genericFiles: "accept";
        readonly addFiles: (files: readonly File[]) => void;
      }
    | {
        readonly genericFiles: "reject";
        readonly onUnsupportedFiles: (files: readonly File[]) => void;
      }
    | {
        readonly genericFiles: "fallthrough";
      };
  readonly appendReferenceText?: ((text: string) => void) | undefined;
  /** Absolute paths from desktop OS drops that should become @mentions (folders). */
  readonly appendPathMentions?: ((paths: readonly string[]) => void) | undefined;
  readonly focusComposer?: (() => void) | undefined;
  readonly dragDepthRef?: { current: number } | undefined;
  readonly setIsDragOverComposer: (dragging: boolean) => void;
}) {
  const {
    addImages,
    fileSupport,
    appendReferenceText,
    appendPathMentions,
    disabled = false,
    focusComposer,
    setIsDragOverComposer,
  } = input;
  const internalDragDepthRef = useRef(0);
  const dragDepthRef = input.dragDepthRef ?? internalDragDepthRef;
  const nativeImageProbeInFlightRef = useRef(false);

  const handleSplitFiles = (files: ComposerDropzoneFileSplit): boolean => {
    if (disabled) return false;
    if (!shouldHandleComposerDropzoneFiles(files, fileSupport.genericFiles)) {
      return false;
    }
    if (files.imageFiles.length > 0) {
      addImages(files.imageFiles);
    }
    if (files.genericFiles.length > 0) {
      if (fileSupport.genericFiles === "accept") {
        fileSupport.addFiles(files.genericFiles);
      } else if (fileSupport.genericFiles === "reject") {
        fileSupport.onUnsupportedFiles(files.genericFiles);
      }
    }
    return true;
  };

  const resetComposerDragState = () => {
    writeDragDepth(dragDepthRef, 0);
    setIsDragOverComposer(false);
  };

  const onComposerPaste = (event: ClipboardEvent<HTMLElement>) => {
    if (event.defaultPrevented) return;
    const files = collectComposerClipboardFiles(event.clipboardData);
    if (disabled) {
      if (files.length > 0) event.preventDefault();
      return;
    }
    if (files.length === 0) {
      // WebKitGTK (Linux desktop) exposes no files for a pasted image; ask the desktop shell
      // when the clipboard carries an explicit image signal or has no text/URL payload (plain
      // link/text pastes never invoke the native image clipboard reader).
      if (shouldProbeDesktopClipboardImage(event.clipboardData)) {
        const hasNativeImageReader =
          typeof window !== "undefined" &&
          typeof window.desktopBridge?.clipboard?.readImagePngDataUrl === "function";
        if (hasNativeImageReader && hasExplicitClipboardImageSignal(event.clipboardData)) {
          event.preventDefault();
        }
        if (nativeImageProbeInFlightRef.current) {
          return;
        }
        nativeImageProbeInFlightRef.current = true;
        void readDesktopClipboardImageFile()
          .then((file) => {
            if (file) handleSplitFiles({ imageFiles: [file], genericFiles: [] });
          })
          .finally(() => {
            nativeImageProbeInFlightRef.current = false;
          });
      }
      return;
    }
    const handled = handleSplitFiles(splitComposerDropzoneFiles(files));
    if (handled) event.preventDefault();
  };

  const onComposerDragEnter = (event: DragEvent<HTMLDivElement>) => {
    if (shouldBlockDisabledComposerDropzoneTransfer(disabled, event.dataTransfer.types)) {
      event.preventDefault();
      resetComposerDragState();
      return;
    }
    if (!isComposerHandledDragForMode(event.dataTransfer, fileSupport.genericFiles)) return;
    event.preventDefault();
    if (isComposerDropzoneInternalDragTransition(event.currentTarget, event.relatedTarget)) {
      return;
    }
    writeDragDepth(dragDepthRef, 1);
    setIsDragOverComposer(true);
  };

  const onComposerDragOver = (event: DragEvent<HTMLDivElement>) => {
    if (shouldBlockDisabledComposerDropzoneTransfer(disabled, event.dataTransfer.types)) {
      event.preventDefault();
      event.dataTransfer.dropEffect = "none";
      resetComposerDragState();
      return;
    }
    if (!isComposerHandledDragForMode(event.dataTransfer, fileSupport.genericFiles)) return;
    event.preventDefault();
    event.dataTransfer.dropEffect = "copy";
    setIsDragOverComposer(true);
  };

  const onComposerDragLeave = (event: DragEvent<HTMLDivElement>) => {
    if (shouldBlockDisabledComposerDropzoneTransfer(disabled, event.dataTransfer.types)) {
      event.preventDefault();
      resetComposerDragState();
      return;
    }
    if (!isComposerHandledDragForMode(event.dataTransfer, fileSupport.genericFiles)) return;
    event.preventDefault();
    if (isComposerDropzoneInternalDragTransition(event.currentTarget, event.relatedTarget)) {
      return;
    }
    resetComposerDragState();
  };

  const onComposerDrop = (event: DragEvent<HTMLDivElement>) => {
    if (shouldBlockDisabledComposerDropzoneTransfer(disabled, event.dataTransfer.types)) {
      event.preventDefault();
      resetComposerDragState();
      return;
    }
    const referenceText = event.dataTransfer.getData(CHAT_FILE_REFERENCE_DRAG_TYPE);
    if (referenceText) {
      event.preventDefault();
      resetComposerDragState();
      appendReferenceText?.(referenceText);
      return;
    }
    if (!event.dataTransfer.types.includes("Files")) {
      return;
    }
    // Desktop OS drops: resolve absolute paths so folders become @mentions
    // instead of unreadable attachment blobs (#351).
    const dropped = splitDroppedComposerFiles({
      files: event.dataTransfer.files,
      items: event.dataTransfer.items,
    });
    const splitFiles = {
      imageFiles: dropped.imageFiles,
      genericFiles: dropped.genericFiles,
    };
    const hasPathMentions = dropped.pathMentions.length > 0;
    if (
      !hasPathMentions &&
      shouldResetComposerDropzoneAfterUnhandledFileDrop(splitFiles, fileSupport.genericFiles)
    ) {
      if (shouldPreventDefaultForUnhandledFileDrop(splitFiles, fileSupport.genericFiles)) {
        event.preventDefault();
      }
      resetComposerDragState();
      return;
    }
    event.preventDefault();
    resetComposerDragState();
    if (hasPathMentions) {
      appendPathMentions?.(dropped.pathMentions);
    }
    handleSplitFiles(splitFiles);
    focusComposer?.();
  };

  useEffect(() => {
    if (!disabled) return;
    writeDragDepth(dragDepthRef, 0);
    setIsDragOverComposer(false);
  }, [disabled, dragDepthRef, setIsDragOverComposer]);

  return {
    onComposerPaste,
    onComposerDragEnter,
    onComposerDragOver,
    onComposerDragLeave,
    onComposerDrop,
    resetComposerDragState,
  };
}

// The drag-depth cell is a caller-shared mutable counter (a ref in spirit,
// but typed as a plain object across component boundaries). Writing it via a
// module helper states that contract explicitly and keeps the mutation out of
// the compiled hook body, which React Compiler would otherwise reject as an
// argument mutation.
function writeDragDepth(depth: { current: number }, value: number): void {
  depth.current = value;
}
