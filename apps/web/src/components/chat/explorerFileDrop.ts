// FILE: explorerFileDrop.ts
// Purpose: Drops onto the Explorer tree: local files dragged in from the OS are
//          uploaded into the folder under the pointer (on the host the Explorer
//          shows), and the tree's own rows are moved into that folder.
// Layer: Chat workspace-browsing UI behavior
// Exports: useExplorerFileDrop, setExplorerEntriesDragData, endExplorerEntriesDrag,
//          EXPLORER_DROP_DIRECTORY_ATTRIBUTE, EXPLORER_DROP_TARGET_CLASS_NAME,
//          invalidateExplorerDirectories

import { LOCAL_HOST_ID, type HostId } from "@saint/shared/hostId";
import { type QueryClient, useQueryClient } from "@tanstack/react-query";
import { type DragEvent as ReactDragEvent, useState } from "react";

import { apiFor } from "~/hosts/hostScope";
import { CHAT_FILE_REFERENCE_DRAG_TYPE } from "~/lib/chatReferences";
import { projectQueryKeys } from "~/lib/projectReactQuery";
import { uploadFilesToWorkspace, type WorkspaceUploadEntry } from "~/lib/workspaceUpload";
import { toastManager } from "../ui/toast";
import { explorerMovableEntries } from "./explorerSelection";

const MAX_DROPPED_FOLDER_DEPTH = 32;
const MAX_DROPPED_FOLDER_FILES = 5_000;

interface DroppedFileSystemEntry {
  readonly isDirectory: boolean;
  readonly isFile: boolean;
  readonly name: string;
  readonly file?: (success: (file: File) => void, error?: (err: unknown) => void) => void;
  readonly createReader?: () => {
    readonly readEntries: (
      success: (entries: readonly DroppedFileSystemEntry[]) => void,
      error?: (err: unknown) => void,
    ) => void;
  };
}

export interface CollectedExplorerDrop {
  readonly entries: WorkspaceUploadEntry[];
  readonly emptyDirectories: string[];
  readonly failures: Array<{ readonly name: string; readonly message: string }>;
  readonly hasNestedFolders: boolean;
}

function joinRelativeDirectory(base: string | null, segment: string): string {
  const cleanBase = base?.replace(/^\/+|\/+$/gu, "") ?? "";
  const cleanSegment = segment.replace(/^\/+|\/+$/gu, "");
  if (!cleanBase) return cleanSegment;
  if (!cleanSegment) return cleanBase;
  return `${cleanBase}/${cleanSegment}`;
}

function readAllDirectoryEntries(
  directoryEntry: DroppedFileSystemEntry,
): Promise<readonly DroppedFileSystemEntry[]> {
  if (typeof directoryEntry.createReader !== "function") {
    return Promise.reject(new Error("Folder reading is not supported in this browser."));
  }
  const reader = directoryEntry.createReader();
  return new Promise((resolve, reject) => {
    const collected: DroppedFileSystemEntry[] = [];
    const readNextBatch = () => {
      reader.readEntries(
        (batch) => {
          if (!batch || batch.length === 0) {
            resolve(collected);
            return;
          }
          collected.push(...batch);
          readNextBatch();
        },
        (error) => reject(error instanceof Error ? error : new Error(String(error))),
      );
    };
    readNextBatch();
  });
}

function readEntryFile(fileEntry: DroppedFileSystemEntry): Promise<File> {
  if (typeof fileEntry.file !== "function") {
    return Promise.reject(new Error(`Could not read ${fileEntry.name}.`));
  }
  return new Promise((resolve, reject) => {
    fileEntry.file!(
      (file) => resolve(file),
      (error) => reject(error instanceof Error ? error : new Error(String(error))),
    );
  });
}

interface CapturedDropSeed {
  readonly rootEntries: readonly DroppedFileSystemEntry[];
  readonly fallbackFiles: readonly File[];
}

/**
 * Captures `dataTransfer.items` synchronously during the `drop` event tick before
 * WKWebView/WebView2 clears the DataTransfer list.
 */
function captureDropSeed(dataTransfer: DataTransfer): CapturedDropSeed {
  const fallbackFiles = Array.from(dataTransfer.files ?? []);
  const rootEntries: DroppedFileSystemEntry[] = [];
  const items = Array.from(dataTransfer.items ?? []);
  for (const item of items) {
    if (item.kind !== "file") continue;
    const maybeGetEntry = (
      item as DataTransferItem & { webkitGetAsEntry?: () => DroppedFileSystemEntry | null }
    ).webkitGetAsEntry;
    if (typeof maybeGetEntry !== "function") continue;
    try {
      const entry = maybeGetEntry.call(item);
      if (entry && (entry.isDirectory || entry.isFile)) {
        rootEntries.push(entry);
      }
    } catch {
      continue;
    }
  }
  return { rootEntries, fallbackFiles };
}

/**
 * Expands dropped files and folders (recursively via `FileSystemEntry`) into
 * flat per-file upload entries plus empty directories to create.
 */
export async function collectDroppedExplorerEntries(
  seed: CapturedDropSeed,
  baseDirectory: string | null,
): Promise<CollectedExplorerDrop> {
  const entries: WorkspaceUploadEntry[] = [];
  const emptyDirectories: string[] = [];
  const failures: Array<{ readonly name: string; readonly message: string }> = [];
  let hasNestedFolders = false;

  if (seed.rootEntries.length === 0 || !seed.rootEntries.some((entry) => entry.isDirectory)) {
    return {
      entries: seed.fallbackFiles.map((file) => ({ file, directory: baseDirectory })),
      emptyDirectories,
      failures,
      hasNestedFolders: false,
    };
  }

  hasNestedFolders = true;
  let limitExceeded = false;

  const walk = async (
    entry: DroppedFileSystemEntry,
    parentDirectory: string | null,
    depth: number,
  ): Promise<boolean> => {
    if (limitExceeded) return false;
    const safeName = entry.name.trim();
    if (!safeName || safeName === "." || safeName === ".." || /[\\/\0]/.test(safeName)) {
      failures.push({ name: entry.name || "entry", message: "Invalid entry name." });
      return false;
    }
    if (entry.isFile) {
      if (entries.length >= MAX_DROPPED_FOLDER_FILES) {
        limitExceeded = true;
        failures.push({
          name: safeName,
          message: `Folder upload limit exceeded (max ${MAX_DROPPED_FOLDER_FILES} files).`,
        });
        return false;
      }
      try {
        const file = await readEntryFile(entry);
        entries.push({ file, directory: parentDirectory });
        return true;
      } catch (error) {
        failures.push({
          name: safeName,
          message: error instanceof Error ? error.message : String(error),
        });
        return false;
      }
    }
    if (entry.isDirectory) {
      if (depth >= MAX_DROPPED_FOLDER_DEPTH) {
        failures.push({
          name: safeName,
          message: `Folder nesting exceeds maximum depth (${MAX_DROPPED_FOLDER_DEPTH}).`,
        });
        return false;
      }
      const nextDirectory = joinRelativeDirectory(parentDirectory, safeName);
      let children: readonly DroppedFileSystemEntry[];
      try {
        children = await readAllDirectoryEntries(entry);
      } catch (error) {
        failures.push({
          name: safeName,
          message: error instanceof Error ? error.message : String(error),
        });
        return false;
      }
      if (children.length === 0) {
        emptyDirectories.push(nextDirectory);
        return true;
      }
      let createdAnyChild = false;
      for (const child of children) {
        if (await walk(child, nextDirectory, depth + 1)) {
          createdAnyChild = true;
        }
      }
      if (!createdAnyChild && !limitExceeded) {
        emptyDirectories.push(nextDirectory);
      }
      return createdAnyChild;
    }
    return false;
  };

  for (const rootEntry of seed.rootEntries) {
    await walk(rootEntry, baseDirectory, 0);
  }

  return { entries, emptyDirectories, failures, hasNestedFolders };
}

/**
 * Rows carry the folder a drop on them lands in: a folder row its own path, a
 * file row its parent ("" for the workspace root).
 */
export const EXPLORER_DROP_DIRECTORY_ATTRIBUTE = "data-explorer-drop-dir";

// Same tint the chat pane shows while a file is dragged over the composer.
export const EXPLORER_DROP_TARGET_CLASS_NAME = "bg-info/8 ring-1 ring-inset ring-info/30";

export function explorerDropDirectoryFor(entry: {
  readonly path: string;
  readonly kind: string;
}): string {
  if (entry.kind === "directory") return entry.path;
  const slash = entry.path.lastIndexOf("/");
  return slash === -1 ? "" : entry.path.slice(0, slash);
}

// Rows dragged inside the Explorer carry this next to their composer file
// reference, so the tree can tell its own drags apart and move them.
const EXPLORER_ENTRIES_DRAG_TYPE = "application/x-saint-explorer-entries";

interface ExplorerEntriesDrag {
  readonly cwd: string;
  readonly paths: readonly string[];
}

// dragover can read a drag's types but not its data, so the drag in progress is
// kept here to skip the tint over folders a drop would not change.
let activeEntriesDrag: ExplorerEntriesDrag | null = null;

export function setExplorerEntriesDragData(
  dataTransfer: DataTransfer,
  drag: ExplorerEntriesDrag,
): void {
  dataTransfer.setData(EXPLORER_ENTRIES_DRAG_TYPE, JSON.stringify(drag));
  // Copy keeps the composer accepting the row as a reference.
  dataTransfer.effectAllowed = "copyMove";
  activeEntriesDrag = drag;
}

export function endExplorerEntriesDrag(): void {
  activeEntriesDrag = null;
}

function readEntriesDrag(dataTransfer: DataTransfer): ExplorerEntriesDrag | null {
  try {
    const value = JSON.parse(dataTransfer.getData(EXPLORER_ENTRIES_DRAG_TYPE)) as {
      readonly cwd?: unknown;
      readonly paths?: unknown;
    };
    return typeof value.cwd === "string" &&
      Array.isArray(value.paths) &&
      value.paths.every((path) => typeof path === "string")
      ? { cwd: value.cwd, paths: value.paths as string[] }
      : null;
  } catch {
    return null;
  }
}

function isExplorerEntriesDrag(event: ReactDragEvent): boolean {
  return event.dataTransfer.types.includes(EXPLORER_ENTRIES_DRAG_TYPE);
}

// OS file drags carry "Files"; rows dragged out of the Explorer itself carry a
// file reference and must keep going to the composer.
function isOsFileDrag(event: ReactDragEvent): boolean {
  const types = event.dataTransfer.types;
  return types.includes("Files") && !types.includes(CHAT_FILE_REFERENCE_DRAG_TYPE);
}

// Base key lengths come from the key builders, so a new key segment cannot silently stop
// the refresh from matching.
const LOCAL_KEY_LENGTH_BY_KIND: Record<string, number> = {
  "list-directories": projectQueryKeys.listDirectories("", "", true).length,
  "search-entries": projectQueryKeys.searchEntries("", "", 0).length,
  "read-file": projectQueryKeys.readFile("", "").length,
};

/**
 * Refetches every cached directory listing of `cwd` on `hostId`. Remote hosts append their
 * host id after the usual key (`withHostKey`), so a local refresh must not touch a remote
 * host's listing of the same path.
 */
export function invalidateExplorerDirectories(
  queryClient: QueryClient,
  cwd: string,
  hostId: HostId,
): Promise<void> {
  return queryClient.invalidateQueries({
    predicate: ({ queryKey }) => {
      if (queryKey[0] !== "projects" || queryKey[2] !== cwd) return false;
      const localLength = LOCAL_KEY_LENGTH_BY_KIND[String(queryKey[1])];
      if (localLength === undefined) return false;
      return hostId === LOCAL_HOST_ID
        ? queryKey.length === localLength
        : queryKey[localLength] === hostId;
    },
  });
}

function dropDirectoryAt(event: ReactDragEvent): string {
  const row = (event.target as Element | null)?.closest?.(`[${EXPLORER_DROP_DIRECTORY_ATTRIBUTE}]`);
  return row?.getAttribute(EXPLORER_DROP_DIRECTORY_ATTRIBUTE) ?? "";
}

/**
 * Drop handlers for the tree body plus the folder currently targeted (null
 * while nothing is dragged over it, "" for the workspace root). `onMoveEntries`
 * receives only the dragged paths that the drop actually moves.
 */
export function useExplorerFileDrop(
  workspaceRoot: string | null,
  onMoveEntries?: (paths: string[], directory: string) => void,
  hostId: HostId = LOCAL_HOST_ID,
) {
  const queryClient = useQueryClient();
  const [dropDirectory, setDropDirectory] = useState<string | null>(null);
  const uploadEnabled = workspaceRoot !== null;
  const moveEnabled = workspaceRoot !== null && onMoveEntries !== undefined;

  const onDragOver = (event: ReactDragEvent<HTMLElement>) => {
    if (moveEnabled && isExplorerEntriesDrag(event)) {
      event.preventDefault();
      event.stopPropagation();
      const next = dropDirectoryAt(event);
      // A drag from another window is checked on drop instead.
      const drag = activeEntriesDrag;
      const moves =
        !drag ||
        (drag.cwd === workspaceRoot && explorerMovableEntries(drag.paths, next).length > 0);
      event.dataTransfer.dropEffect = moves ? "move" : "none";
      const target = moves ? next : null;
      if (target !== dropDirectory) setDropDirectory(target);
      return;
    }
    if (!uploadEnabled || !isOsFileDrag(event)) return;
    // Handled here so the chat pane underneath does not also attach the file.
    event.preventDefault();
    event.stopPropagation();
    event.dataTransfer.dropEffect = "copy";
    const next = dropDirectoryAt(event);
    if (next !== dropDirectory) setDropDirectory(next);
  };

  const onDragLeave = (event: ReactDragEvent<HTMLElement>) => {
    if (!uploadEnabled) return;
    if (!event.currentTarget.contains(event.relatedTarget as Node | null)) {
      setDropDirectory(null);
    }
  };

  const onDrop = (event: ReactDragEvent<HTMLElement>) => {
    if (moveEnabled && isExplorerEntriesDrag(event)) {
      event.preventDefault();
      event.stopPropagation();
      setDropDirectory(null);
      const drag = readEntriesDrag(event.dataTransfer);
      endExplorerEntriesDrag();
      if (!drag || drag.cwd !== workspaceRoot) return;
      const directory = dropDirectoryAt(event);
      const paths = explorerMovableEntries(drag.paths, directory);
      if (paths.length > 0) onMoveEntries?.(paths, directory);
      return;
    }
    if (!workspaceRoot || !isOsFileDrag(event)) return;
    event.preventDefault();
    event.stopPropagation();
    setDropDirectory(null);
    const directory = dropDirectoryAt(event) || null;
    // Capture DataTransfer entries synchronously before WKWebView/WebView2 clears them.
    const seed = captureDropSeed(event.dataTransfer);
    if (seed.fallbackFiles.length === 0 && seed.rootEntries.length === 0) return;
    const target = directory ? `${directory}/` : "the workspace root";
    void (async () => {
      const collected = await collectDroppedExplorerEntries(seed, directory);
      const createdDirectories: string[] = [];
      const failures = [...collected.failures];
      const api = collected.emptyDirectories.length > 0 ? apiFor(hostId) : undefined;
      for (const relativePath of collected.emptyDirectories) {
        if (!api) {
          failures.push({ name: relativePath, message: "This host is not connected." });
          continue;
        }
        try {
          await api.projects.createEntry({
            cwd: workspaceRoot,
            relativePath,
            kind: "directory",
          });
          createdDirectories.push(relativePath);
        } catch (error) {
          failures.push({
            name: relativePath,
            message: error instanceof Error ? error.message : String(error),
          });
        }
      }
      let uploaded: string[] = [];
      if (collected.entries.length > 0) {
        const files = collected.entries.map((entry) => entry.file);
        const uploadResult = await uploadFilesToWorkspace(
          collected.hasNestedFolders
            ? {
                cwd: workspaceRoot,
                directory,
                files,
                entries: collected.entries,
                hostId,
              }
            : { cwd: workspaceRoot, directory, files, hostId },
        );
        uploaded = uploadResult.uploaded;
        failures.push(...uploadResult.failures);
      }
      const totalUploaded = uploaded.length + createdDirectories.length;
      if (totalUploaded > 0 || failures.length > 0) {
        void invalidateExplorerDirectories(queryClient, workspaceRoot, hostId);
      }
      if (totalUploaded > 0) {
        const firstUploaded = uploaded[0] ?? createdDirectories[0]!;
        const noun = collected.hasNestedFolders ? "items" : "files";
        toastManager.add({
          type: "success",
          title:
            totalUploaded === 1
              ? `Uploaded ${firstUploaded}`
              : `Uploaded ${totalUploaded} ${noun} to ${target}`,
        });
      }
      for (const failure of failures) {
        toastManager.add({
          type: "error",
          title: `Could not upload ${failure.name}`,
          description: failure.message,
        });
      }
    })();
  };

  return {
    dropDirectory,
    handlers: uploadEnabled ? { onDragOver, onDragLeave, onDrop } : {},
  };
}
