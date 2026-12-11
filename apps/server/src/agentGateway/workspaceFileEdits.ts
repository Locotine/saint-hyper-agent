// FILE: workspaceFileEdits.ts
// Purpose: Apply compiler-computed text edits to workspace files in place, all
//          or nothing, so an agent does not have to retype them file by file.
// Layer: Agent gateway tools

import { randomUUID } from "node:crypto";
import { readFile, realpath, rename, rm, stat, writeFile } from "node:fs/promises";
import path from "node:path";

import { isPathInside } from "@saint/shared/pathContainment";

export interface WorkspaceTextEdit {
  /** UTF-16 offset into the file contents the edit was computed against. */
  readonly start: number;
  readonly length: number;
  readonly newText: string;
}

export interface WorkspaceFileEdit {
  readonly relativePath: string;
  /** Contents the edits were computed against; the file must still match. */
  readonly expectedContents: string;
  readonly edits: ReadonlyArray<WorkspaceTextEdit>;
}

export class WorkspaceFileEditError extends Error {
  constructor(
    readonly code: "escapes_workspace" | "stale_file" | "invalid_edit" | "write_failed",
    message: string,
  ) {
    super(message);
  }
}

/** Apply edits back to front so earlier offsets stay valid. */
export function applyTextEdits(contents: string, edits: ReadonlyArray<WorkspaceTextEdit>): string {
  const ordered = edits.toSorted((left, right) => right.start - left.start);
  let result = contents;
  let floor = contents.length;
  for (const edit of ordered) {
    const end = edit.start + edit.length;
    if (edit.start < 0 || edit.length < 0 || end > floor) {
      throw new WorkspaceFileEditError(
        "invalid_edit",
        "Edits overlap or fall outside the file they were computed against.",
      );
    }
    result = result.slice(0, edit.start) + edit.newText + result.slice(end);
    floor = edit.start;
  }
  return result;
}

interface PreparedFile {
  readonly relativePath: string;
  readonly absolutePath: string;
  readonly original: string;
  readonly next: string;
  readonly mode: number;
}

async function prepareFile(canonicalRoot: string, fileEdit: WorkspaceFileEdit) {
  const absolutePath = await realpath(path.resolve(canonicalRoot, fileEdit.relativePath)).catch(
    () => {
      throw new WorkspaceFileEditError(
        "stale_file",
        `File "${fileEdit.relativePath}" no longer exists.`,
      );
    },
  );
  if (!isPathInside(canonicalRoot, absolutePath)) {
    throw new WorkspaceFileEditError(
      "escapes_workspace",
      `Path "${fileEdit.relativePath}" escapes the thread workspace.`,
    );
  }
  const [original, stats] = await Promise.all([readFile(absolutePath, "utf8"), stat(absolutePath)]);
  if (original !== fileEdit.expectedContents) {
    throw new WorkspaceFileEditError(
      "stale_file",
      `File "${fileEdit.relativePath}" changed after the edits were computed; nothing was written. Recompute and retry.`,
    );
  }
  return {
    relativePath: fileEdit.relativePath,
    absolutePath,
    original,
    next: applyTextEdits(original, fileEdit.edits),
    mode: stats.mode,
  } satisfies PreparedFile;
}

async function replaceFile(file: PreparedFile, contents: string): Promise<void> {
  // Same directory keeps the rename on one volume, so it replaces atomically.
  const temporary = `${file.absolutePath}.saint-${randomUUID()}.tmp`;
  try {
    await writeFile(temporary, contents, { encoding: "utf8", mode: file.mode });
    await rename(temporary, file.absolutePath);
  } catch (cause) {
    await rm(temporary, { force: true });
    throw cause;
  }
}

/**
 * Verify every file first, then write. A failure part-way restores the files
 * already written, so the workspace never keeps half of a refactor.
 */
export async function applyWorkspaceFileEdits(
  workspaceRoot: string,
  fileEdits: ReadonlyArray<WorkspaceFileEdit>,
): Promise<ReadonlyArray<{ readonly relativePath: string; readonly edits: number }>> {
  const canonicalRoot = await realpath(workspaceRoot);
  const prepared: PreparedFile[] = [];
  for (const fileEdit of fileEdits) {
    prepared.push(await prepareFile(canonicalRoot, fileEdit));
  }
  const changed = prepared.filter((file) => file.next !== file.original);
  const written: PreparedFile[] = [];
  try {
    for (const file of changed) {
      await replaceFile(file, file.next);
      written.push(file);
    }
  } catch (cause) {
    for (const file of written.toReversed()) {
      await replaceFile(file, file.original).catch(() => undefined);
    }
    throw new WorkspaceFileEditError(
      "write_failed",
      `Writing the edits failed and was rolled back: ${cause instanceof Error ? cause.message : String(cause)}`,
    );
  }
  return changed.map((file) => ({
    relativePath: file.relativePath,
    edits: fileEdits.find((entry) => entry.relativePath === file.relativePath)?.edits.length ?? 0,
  }));
}
