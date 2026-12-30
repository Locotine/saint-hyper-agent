// FILE: clipboardImages.ts
// Purpose: Finds pictures in pasted clipboard data. Apart from the composer hook, so that the
//          terminal can use it without loading the composer's stores.
// Layer: Web clipboard utility
// Exports: collectComposerClipboardFiles, isPlainTextEmptyOrSingleLink,
//          hasExplicitClipboardImageSignal, shouldProbeDesktopClipboardImage

import { parseBareComposerLink } from "~/lib/linkChips";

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
