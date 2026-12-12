// FILE: paths.ts
// Purpose: Workspace path containment, binary/size checks, and atomic file writes
//          shared across the TypeScript Fast Tools fallback engine.
// Layer: Fast Tools core

import { randomUUID } from "node:crypto";
import { readFile, realpath, rename, rm, stat, writeFile } from "node:fs/promises";
import path from "node:path";

import { FAST_TOOLS_MAX_FILE_BYTES, type FastToolsErrorCode } from "@saint/contracts";
import { isWindowsAbsolutePath } from "@saint/shared/path";
import { isContainedPath, resolveRealPathWithinRoot } from "../workspace/realPathContainment.ts";
import { isLikelyBinaryBytes } from "./hashline.ts";

export class FastToolsError extends Error {
  constructor(
    readonly code: FastToolsErrorCode,
    message: string,
  ) {
    super(message);
    this.name = "FastToolsError";
  }
}

export function normalizeFastWorkspacePath(raw: string): string {
  const trimmed = raw.trim().replaceAll("\\", "/").replace(/^\.\//, "");
  if (
    trimmed.length === 0 ||
    trimmed.includes("\0") ||
    path.posix.isAbsolute(trimmed) ||
    isWindowsAbsolutePath(trimmed) ||
    trimmed
      .split("/")
      .some(
        (segment) => segment === "" || segment === "." || segment === ".." || segment === ".git",
      )
  ) {
    throw new FastToolsError(
      "escapes_workspace",
      `Expected a safe workspace-relative file path, received "${raw}".`,
    );
  }
  return trimmed;
}

export interface ResolvedWorkspaceFile {
  readonly relativePath: string;
  readonly absolutePath: string;
  readonly canonicalRoot: string;
  readonly mode: number;
  readonly size: number;
}

export async function resolveExistingWorkspaceFile(
  cwd: string,
  rawPath: string,
  maxBytes = FAST_TOOLS_MAX_FILE_BYTES,
): Promise<ResolvedWorkspaceFile> {
  const relativePath = normalizeFastWorkspacePath(rawPath);
  let canonicalRoot: string;
  try {
    canonicalRoot = await realpath(cwd);
  } catch {
    throw new FastToolsError("not_found", `Workspace root "${cwd}" does not exist.`);
  }
  const candidate = path.resolve(canonicalRoot, relativePath);
  if (!isContainedPath(canonicalRoot, candidate)) {
    throw new FastToolsError(
      "escapes_workspace",
      `Path "${relativePath}" escapes the thread workspace.`,
    );
  }
  let realFile: string | null;
  try {
    realFile = await resolveRealPathWithinRoot(canonicalRoot, candidate);
  } catch (cause) {
    const code = (cause as NodeJS.ErrnoException | null)?.code;
    if (code === "ENOENT") {
      throw new FastToolsError("not_found", `File "${relativePath}" does not exist.`);
    }
    throw new FastToolsError(
      "internal",
      `Unable to resolve "${relativePath}": ${cause instanceof Error ? cause.message : String(cause)}`,
    );
  }
  if (!realFile) {
    throw new FastToolsError(
      "escapes_workspace",
      `Path "${relativePath}" resolves outside the thread workspace.`,
    );
  }
  const fileStat = await stat(realFile).catch((cause) => {
    throw new FastToolsError(
      "not_found",
      `Unable to stat "${relativePath}": ${cause instanceof Error ? cause.message : String(cause)}`,
    );
  });
  if (!fileStat.isFile()) {
    throw new FastToolsError("invalid_input", `Path "${relativePath}" is not a regular file.`);
  }
  if (fileStat.size > maxBytes) {
    throw new FastToolsError(
      "file_too_large",
      `File "${relativePath}" is ${fileStat.size} bytes (limit ${maxBytes} bytes).`,
    );
  }
  return {
    relativePath,
    absolutePath: realFile,
    canonicalRoot,
    mode: fileStat.mode,
    size: fileStat.size,
  };
}

export async function readWorkspaceTextFile(
  cwd: string,
  rawPath: string,
): Promise<{
  readonly file: ResolvedWorkspaceFile;
  readonly bytes: Uint8Array;
  readonly text: string;
}> {
  const file = await resolveExistingWorkspaceFile(cwd, rawPath);
  const buffer = await readFile(file.absolutePath);
  const bytes = new Uint8Array(buffer.buffer, buffer.byteOffset, buffer.byteLength);
  if (isLikelyBinaryBytes(bytes)) {
    throw new FastToolsError("binary_file", `File "${file.relativePath}" appears to be binary.`);
  }
  return {
    file,
    bytes,
    text: buffer.toString("utf8"),
  };
}

const WINDOWS_TRANSIENT_RENAME_CODES = new Set(["EPERM", "EBUSY", "EACCES"]);

export async function writeWorkspaceFileAtomic(
  absolutePath: string,
  content: string | Uint8Array,
  mode?: number,
): Promise<void> {
  const tempPath = `${absolutePath}.saint-${randomUUID()}.tmp`;
  try {
    await writeFile(tempPath, content, mode !== undefined ? { mode } : undefined);
    let lastError: unknown;
    for (let attempt = 0; attempt < 6; attempt += 1) {
      try {
        await rename(tempPath, absolutePath);
        return;
      } catch (cause) {
        lastError = cause;
        const code = (cause as NodeJS.ErrnoException | null)?.code;
        if (process.platform === "win32" && code && WINDOWS_TRANSIENT_RENAME_CODES.has(code)) {
          await new Promise((resolve) => setTimeout(resolve, 15 * (attempt + 1)));
          continue;
        }
        throw cause;
      }
    }
    throw lastError;
  } catch (cause) {
    await rm(tempPath, { force: true }).catch(() => undefined);
    throw new FastToolsError(
      "write_failed",
      `Failed to write "${absolutePath}": ${cause instanceof Error ? cause.message : String(cause)}`,
    );
  }
}
