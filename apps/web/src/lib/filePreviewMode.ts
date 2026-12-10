// FILE: filePreviewMode.ts
// Purpose: Shared sticky Source/Preview mode resolution and persistence for
//          previewable text files (Markdown, HTML, Mermaid) across WorkspaceFilePreview
//          and its host surfaces (Explorer, Editor, Dock file pane, Hub Library).
// Layer: Web UI state/preference helper
// Exports: PreviewableFileKind, FilePreviewModesByKind,
//          DOCK_EXPLORER_PREVIEW_MODE_STORAGE_KEY, EDITOR_PREVIEW_MODE_STORAGE_KEY,
//          DOCK_FILE_PREVIEW_MODE_STORAGE_KEY, LIBRARY_PREVIEW_MODE_STORAGE_KEY,
//          isMarkdownPreviewablePath, resolvePreviewableFileKind,
//          resolveFilePreviewEnabled, withFilePreviewMode,
//          readStoredFilePreviewModes, updateStoredFilePreviewMode

import {
  isHtmlPreviewablePath,
  isMermaidPreviewablePath,
  lowerCaseExtensionOf,
} from "@saint/shared/localPreviewFiles";
import * as Schema from "effect/Schema";

import { getLocalStorageItemOrNull, setLocalStorageItem } from "~/hooks/useLocalStorage";

const MARKDOWN_PREVIEW_EXTENSIONS = new Set([".markdown", ".md", ".mdx"]);

export type PreviewableFileKind = "markdown" | "html" | "mermaid";

const StoredFilePreviewModesSchema = Schema.Struct({
  markdown: Schema.optionalKey(Schema.Boolean),
  html: Schema.optionalKey(Schema.Boolean),
  mermaid: Schema.optionalKey(Schema.Boolean),
});

export type FilePreviewModesByKind = typeof StoredFilePreviewModesSchema.Type;

export const DOCK_EXPLORER_PREVIEW_MODE_STORAGE_KEY = "saint:dock-explorer:preview-modes:v1";
export const EDITOR_PREVIEW_MODE_STORAGE_KEY = "saint:editor:preview-modes:v1";
export const DOCK_FILE_PREVIEW_MODE_STORAGE_KEY = "saint:dock-file:preview-modes:v1";
export const LIBRARY_PREVIEW_MODE_STORAGE_KEY = "saint:library:preview-modes:v1";

export function isMarkdownPreviewablePath(filePath: string): boolean {
  const extension = lowerCaseExtensionOf(filePath);
  return extension !== null && MARKDOWN_PREVIEW_EXTENSIONS.has(extension);
}

export function resolvePreviewableFileKind(filePath: string | null): PreviewableFileKind | null {
  if (filePath === null) {
    return null;
  }
  if (isMarkdownPreviewablePath(filePath)) {
    return "markdown";
  }
  if (isHtmlPreviewablePath(filePath)) {
    return "html";
  }
  if (isMermaidPreviewablePath(filePath)) {
    return "mermaid";
  }
  return null;
}

export function withFilePreviewMode(
  modes: FilePreviewModesByKind,
  kind: PreviewableFileKind,
  rendered: boolean,
): FilePreviewModesByKind {
  switch (kind) {
    case "markdown":
      return { ...modes, markdown: rendered };
    case "html":
      return { ...modes, html: rendered };
    case "mermaid":
      return { ...modes, mermaid: rendered };
  }
}

export function resolveFilePreviewEnabled(options: {
  kind: PreviewableFileKind | null;
  markdownPreviewDefault: boolean;
  controlledEnabled?: boolean | undefined;
  preferredModes?: FilePreviewModesByKind | undefined;
}): boolean {
  if (options.kind === null) {
    return false;
  }
  if (options.controlledEnabled !== undefined) {
    return options.controlledEnabled;
  }
  const preferred = options.preferredModes?.[options.kind];
  if (preferred !== undefined) {
    return preferred;
  }
  // HTML and standalone Mermaid files open rendered; Markdown follows the surface default.
  return options.kind === "html" || options.kind === "mermaid" || options.markdownPreviewDefault;
}

export function readStoredFilePreviewModes(storageKey: string): FilePreviewModesByKind {
  return getLocalStorageItemOrNull(storageKey, StoredFilePreviewModesSchema) ?? {};
}

export function updateStoredFilePreviewMode(
  storageKey: string,
  kind: PreviewableFileKind,
  rendered: boolean,
): FilePreviewModesByKind {
  const next = withFilePreviewMode(readStoredFilePreviewModes(storageKey), kind, rendered);
  setLocalStorageItem(storageKey, next, StoredFilePreviewModesSchema);
  return next;
}
