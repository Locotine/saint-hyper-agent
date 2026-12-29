// FILE: localPreviewFiles.ts
// Purpose: Single source of truth for the /api/local-image route shape consumed by
//          both the server (HTTP route + filesystem allowlist) and the web client
//          (URL builder + markdown image source detection). The route serves every
//          allowlisted preview file: images (rendered via <img>), videos, PDFs and
//          Office documents (drawn by the in-app viewers).
// Layer: Shared utility (no runtime dependencies)
// Exports: route path, preview-file extension allowlists, and helper predicates
//          derived from them.

export const LOCAL_IMAGE_ROUTE_PATH = "/api/local-image" as const;

// Lower-case extensions (with leading dot) that the server is willing to serve and
// the web client is willing to treat as local-image markdown sources. Keep these in
// sync with the MIME allowlist used elsewhere; this list is the canonical answer.
export const SUPPORTED_LOCAL_IMAGE_EXTENSIONS = [
  ".avif",
  ".bmp",
  ".gif",
  ".heic",
  ".heif",
  ".ico",
  ".jpeg",
  ".jpg",
  ".png",
  ".svg",
  ".tiff",
  ".webp",
] as const;

const SUPPORTED_LOCAL_IMAGE_EXTENSIONS_SET: ReadonlySet<string> = new Set(
  SUPPORTED_LOCAL_IMAGE_EXTENSIONS,
);

/** Lower-cased extension (with leading dot) of a path, or null when there is none. */
export function lowerCaseExtensionOf(filePath: string): string | null {
  const dot = filePath.lastIndexOf(".");
  if (dot < 0) return null;
  return filePath.slice(dot).toLowerCase();
}

export function isSupportedLocalImagePath(filePath: string): boolean {
  const extension = lowerCaseExtensionOf(filePath);
  return extension !== null && SUPPORTED_LOCAL_IMAGE_EXTENSIONS_SET.has(extension);
}

export const SUPPORTED_LOCAL_PDF_EXTENSION = ".pdf" as const;

export function isSupportedLocalPdfPath(filePath: string): boolean {
  return lowerCaseExtensionOf(filePath) === SUPPORTED_LOCAL_PDF_EXTENSION;
}

export type OfficePreviewKind = "docx" | "xlsx" | "pptx";

// Keep in sync with `preview_kind` in http_native.rs.
const OFFICE_KIND_BY_EXTENSION: ReadonlyMap<string, OfficePreviewKind> = new Map([
  ...[".docx", ".docm", ".dotx"].map((extension) => [extension, "docx"] as const),
  ...[".xlsx", ".xlsm", ".xltx"].map((extension) => [extension, "xlsx"] as const),
  ...[".pptx", ".pptm", ".ppsx", ".potx"].map((extension) => [extension, "pptx"] as const),
]);

/** Which Office viewer shows a file, or null when it is not a Word, Excel or PowerPoint file. */
export function officePreviewKindOf(filePath: string): OfficePreviewKind | null {
  return OFFICE_KIND_BY_EXTENSION.get(lowerCaseExtensionOf(filePath) ?? "") ?? null;
}

// What the Office viewers cannot draw: the server turns it into PDF. Keep in sync with
// `can_convert` in office_pdf.rs.
const PDF_CONVERTED_EXTENSIONS: ReadonlySet<string> = new Set([
  ".doc",
  ".odp",
  ".ods",
  ".odt",
  ".ppt",
  ".rtf",
  ".xls",
]);

/** Whether a document is shown as the PDF its host makes of it. */
export function isPdfConvertedDocumentPath(filePath: string): boolean {
  return PDF_CONVERTED_EXTENSIONS.has(lowerCaseExtensionOf(filePath) ?? "");
}

// The player shows sound files too.
export const SUPPORTED_LOCAL_VIDEO_EXTENSIONS = [
  ".aac",
  ".flac",
  ".m4a",
  ".mp3",
  ".oga",
  ".ogg",
  ".opus",
  ".wav",
  ".m4v",
  ".mkv",
  ".mov",
  ".mp4",
  ".ogv",
  ".webm",
] as const;

const SUPPORTED_LOCAL_VIDEO_EXTENSIONS_SET: ReadonlySet<string> = new Set(
  SUPPORTED_LOCAL_VIDEO_EXTENSIONS,
);

export function isSupportedLocalVideoPath(filePath: string): boolean {
  const extension = lowerCaseExtensionOf(filePath);
  return extension !== null && SUPPORTED_LOCAL_VIDEO_EXTENSIONS_SET.has(extension);
}

// Full allowlist for the /api/local-image serving route. Markdown image source
// detection (below) intentionally stays image-only: a `.pdf` or video link in chat
// markdown must never be inlined as an <img>.
export function isSupportedLocalPreviewFilePath(filePath: string): boolean {
  return (
    isSupportedLocalImagePath(filePath) ||
    isSupportedLocalVideoPath(filePath) ||
    isSupportedLocalPdfPath(filePath) ||
    officePreviewKindOf(filePath) !== null ||
    isPdfConvertedDocumentPath(filePath)
  );
}

// Built from the canonical extensions list so the web regex never drifts from the
// server allowlist. Anchored at end-of-string to match `.png`-style suffixes only.
export const SUPPORTED_LOCAL_IMAGE_EXTENSION_REGEX: RegExp = (() => {
  const escaped = SUPPORTED_LOCAL_IMAGE_EXTENSIONS.map((extension) =>
    extension.slice(1).replaceAll(/[.*+?^${}()|[\]\\]/g, "\\$&"),
  );
  return new RegExp(`\\.(?:${escaped.join("|")})$`, "i");
})();

/**
 * Rendered HTML previews: `${HTML_PREVIEW_ROUTE_PATH}/<grant>/<path in the file's
 * folder>`. The grant in the path scopes every request to one folder, so the
 * page's relative assets (CSS, scripts, images) load without other credentials.
 */
export const HTML_PREVIEW_ROUTE_PATH = "/api/html-preview" as const;

export function isHtmlPreviewablePath(filePath: string): boolean {
  const extension = lowerCaseExtensionOf(filePath);
  return extension === ".html" || extension === ".htm";
}

export const SUPPORTED_MERMAID_EXTENSIONS = [".mmd", ".mermaid"] as const;

export function isMermaidPreviewablePath(filePath: string): boolean {
  const extension = lowerCaseExtensionOf(filePath);
  return extension === ".mmd" || extension === ".mermaid";
}
