// Reads confined workspace text and performs version-checked atomic saves.
// File identity and regular-file checks stay on the opened descriptor.
import { createHash, randomUUID } from "node:crypto";
import { constants as NodeFsConstants, createReadStream, type BigIntStats } from "node:fs";
import * as NodeFs from "node:fs/promises";
import * as NodePath from "node:path";

import { isLocalAbsolutePath } from "@saint/shared/path";
import { normalizeLineEndings } from "@saint/shared/text";
import { isPlainUploadFileName, uploadFileNameCandidates } from "@saint/shared/uploadFileName";
import { Effect, Layer, Path, Stream } from "effect";

import { resolveLocalPreviewGrantRealPath } from "../../localImageFiles";
import { ZIP_MAX_ENTRIES, zipArchiveChunks } from "../../zipArchive";
import {
  WorkspaceFileConflictError,
  WorkspaceFileDeletedError,
  WorkspaceFileSystem,
  WorkspaceFileSystemError,
  type WorkspaceFileSystemShape,
} from "../Services/WorkspaceFileSystem";
import { WorkspaceEntries } from "../Services/WorkspaceEntries";
import { WorkspacePathOutsideRootError } from "../Services/WorkspacePaths";
import { WorkspacePaths } from "../Services/WorkspacePaths";
import {
  isContainedPath,
  prepareRealPathForWriteWithinRoot,
  resolveRealPathForCreateWithinRoot,
  resolveRealPathWithinRoot,
} from "../realPathContainment";

// ponytail: a folder ZIP has no ZIP64, so it stays under 4 GiB with room for deflate overhead.
// Raise both when ZIP64 lands in zipArchive.ts.
const FOLDER_DOWNLOAD_MAX_BYTES = 3 * 1024 ** 3;

/**
 * The regular files under a folder (already resolved inside the workspace), sorted, with paths
 * relative to it. Symlinks are skipped rather than followed, so nothing outside the folder is read.
 */
async function listFolderForDownload(
  realFolder: string,
  displayPath: string,
): Promise<ReadonlyArray<{ readonly absolutePath: string; readonly relativePath: string }>> {
  const files: Array<{ absolutePath: string; relativePath: string }> = [];
  let totalBytes = 0;
  const pending = [""];
  while (pending.length > 0) {
    const relativeDir = pending.pop()!;
    const entries = await NodeFs.readdir(NodePath.join(realFolder, relativeDir), {
      withFileTypes: true,
    });
    for (const entry of entries) {
      if (entry.name === ".git" || entry.name === "node_modules") {
        continue;
      }
      const relativePath = relativeDir === "" ? entry.name : `${relativeDir}/${entry.name}`;
      if (entry.isDirectory()) {
        pending.push(relativePath);
      } else if (entry.isFile()) {
        const absolutePath = NodePath.join(realFolder, relativePath);
        totalBytes += (await NodeFs.stat(absolutePath)).size;
        files.push({ absolutePath, relativePath });
        if (files.length >= ZIP_MAX_ENTRIES || totalBytes > FOLDER_DOWNLOAD_MAX_BYTES) {
          throw new Error(`${displayPath} is too large to download as one ZIP file.`);
        }
      }
    }
  }
  return files.sort((left, right) => left.relativePath.localeCompare(right.relativePath));
}

// A FIFO open is not cancellable: blocking here can strand Node's filesystem workers.
// Windows keeps its existing read flags; POSIX rejects special files after a nonblocking open.
const READ_FILE_FLAGS =
  NodeFsConstants.O_RDONLY | (process.platform === "win32" ? 0 : NodeFsConstants.O_NONBLOCK);
const DEFAULT_READ_FILE_MAX_BYTES = 1_000_000;
const UTF8_BOM = Buffer.from([0xef, 0xbb, 0xbf]);

function fileVersion(bytes: Uint8Array): string {
  return `sha256:${createHash("sha256").update(bytes).digest("hex")}`;
}

function detectLineEnding(contents: string): "lf" | "crlf" | "cr" | "mixed" {
  const crlfCount = contents.match(/\r\n/g)?.length ?? 0;
  const lfCount = contents.match(/(?<!\r)\n/g)?.length ?? 0;
  const crCount = contents.match(/\r(?!\n)/g)?.length ?? 0;
  const styles = Number(crlfCount > 0) + Number(lfCount > 0) + Number(crCount > 0);
  if (styles > 1) return "mixed";
  if (crlfCount > 0) return "crlf";
  if (crCount > 0) return "cr";
  return "lf";
}

function encodeWorkspaceText(
  contents: string,
  encoding: "utf8" | "utf8-bom",
  lineEnding: "lf" | "crlf" | "cr",
): Buffer {
  const normalizedContents = normalizeLineEndings(contents);
  const encodedContents = Buffer.from(
    lineEnding === "lf"
      ? normalizedContents
      : normalizedContents.replaceAll("\n", lineEnding === "crlf" ? "\r\n" : "\r"),
    "utf8",
  );
  return encoding === "utf8-bom" ? Buffer.concat([UTF8_BOM, encodedContents]) : encodedContents;
}

function isBinaryLike(bytes: Uint8Array): boolean {
  return bytes.includes(0);
}

function isFileNotFoundError(cause: unknown): boolean {
  return (cause as NodeJS.ErrnoException | null)?.code === "ENOENT";
}

function errorDetail(cause: unknown): string {
  return cause instanceof Error ? cause.message : String(cause);
}

function sameFileState(left: BigIntStats, right: BigIntStats): boolean {
  return (
    left.dev === right.dev &&
    left.ino === right.ino &&
    left.size === right.size &&
    left.mtimeNs === right.mtimeNs &&
    left.ctimeNs === right.ctimeNs
  );
}

async function readCurrentFileVersion(
  workspaceRoot: string,
  filePath: string,
): Promise<{ readonly version: string; readonly stat: BigIntStats }> {
  const handle = await NodeFs.open(filePath, READ_FILE_FLAGS).catch((cause: unknown) => {
    if (isFileNotFoundError(cause)) {
      throw new WorkspaceFileDeletedError({ cwd: workspaceRoot, relativePath: filePath });
    }
    throw cause;
  });
  try {
    const beforeReadStat = await handle.stat({ bigint: true });
    if (!beforeReadStat.isFile()) throw new Error("Path is not a file.");
    const buffer = Buffer.alloc(DEFAULT_READ_FILE_MAX_BYTES + 1);
    const { bytesRead } = await handle.read(buffer, 0, buffer.length, 0);
    const afterReadStat = await handle.stat({ bigint: true });
    const pathStat = await NodeFs.stat(filePath, { bigint: true }).catch((cause: unknown) => {
      if (isFileNotFoundError(cause)) {
        throw new WorkspaceFileDeletedError({ cwd: workspaceRoot, relativePath: filePath });
      }
      throw cause;
    });
    if (
      !afterReadStat.isFile() ||
      bytesRead > DEFAULT_READ_FILE_MAX_BYTES ||
      afterReadStat.size !== BigInt(bytesRead) ||
      !sameFileState(beforeReadStat, afterReadStat) ||
      !sameFileState(afterReadStat, pathStat)
    ) {
      throw new WorkspaceFileConflictError({ cwd: workspaceRoot, relativePath: filePath });
    }
    return { version: fileVersion(buffer.subarray(0, bytesRead)), stat: afterReadStat };
  } finally {
    await handle.close();
  }
}

function equivalentLocalPaths(left: string, right: string): boolean {
  if (left === right) return true;
  // macOS HFS+ and SMB volumes return NFD paths from realpath() for NFC filenames
  // (e.g. accented Vietnamese characters).
  return process.platform === "darwin" && left.normalize("NFC") === right.normalize("NFC");
}

function isHardLinkUnsupportedError(cause: unknown): boolean {
  const code = (cause as NodeJS.ErrnoException | null)?.code;
  return code === "ENOTSUP" || code === "EOPNOTSUPP" || code === "EPERM" || code === "EXDEV";
}

async function writeFileAtomically(
  workspaceRoot: string,
  filePath: string,
  contents: Uint8Array,
  expectedVersion?: string,
  options?: {
    /** Publish with link(2) instead of rename(2), failing with EEXIST rather than replacing. */
    readonly noClobber?: boolean;
  },
): Promise<void> {
  const realRoot = await NodeFs.realpath(workspaceRoot);
  const targetStat = await NodeFs.stat(filePath).catch((cause: unknown) => {
    if (isFileNotFoundError(cause)) return null;
    throw cause;
  });
  if (expectedVersion !== undefined && targetStat === null) {
    throw new WorkspaceFileDeletedError({ cwd: workspaceRoot, relativePath: filePath });
  }
  if (expectedVersion !== undefined) {
    await NodeFs.access(filePath, NodeFsConstants.W_OK);
  }
  const mode = targetStat === null ? 0o666 : targetStat.mode & 0o777;
  const temporaryPath = NodePath.join(
    NodePath.dirname(filePath),
    `.${NodePath.basename(filePath)}.${process.pid}.${randomUUID()}.tmp`,
  );
  let handle: NodeFs.FileHandle | undefined;
  let temporaryPathValidated = false;
  let temporaryIdentity: { readonly dev: number | bigint; readonly ino: number | bigint } | null =
    null;

  try {
    // O_EXCL prevents a pre-existing link at the temporary name. O_NOFOLLOW is
    // an additional POSIX safeguard; Windows does not implement it reliably.
    const noFollow = process.platform === "win32" ? 0 : NodeFsConstants.O_NOFOLLOW;
    handle = await NodeFs.open(
      temporaryPath,
      NodeFsConstants.O_WRONLY | NodeFsConstants.O_CREAT | NodeFsConstants.O_EXCL | noFollow,
      mode,
    );
    const realTemporaryPath = await resolveRealPathWithinRoot(realRoot, temporaryPath);
    if (realTemporaryPath === null || !equivalentLocalPaths(realTemporaryPath, temporaryPath)) {
      throw new Error("Temporary write path escaped the workspace root.");
    }
    temporaryPathValidated = true;
    const temporaryHandleStat = await handle.stat();
    const temporaryPathStat = await NodeFs.stat(realTemporaryPath);
    if (!temporaryHandleStat.isFile() || !temporaryPathStat.isFile()) {
      throw new Error("Workspace write temporary path is not a regular file.");
    }
    if (
      temporaryHandleStat.dev !== temporaryPathStat.dev ||
      temporaryHandleStat.ino !== temporaryPathStat.ino
    ) {
      throw new Error("Workspace write temporary path changed after open.");
    }
    temporaryIdentity = { dev: temporaryHandleStat.dev, ino: temporaryHandleStat.ino };
    if (targetStat !== null) {
      // open(2) always filters its requested mode through the process umask.
      // Replacement writes must restore the existing file's exact permission
      // bits through the already-validated descriptor before it is renamed.
      await handle.chmod(mode);
    }
    await handle.writeFile(contents);
    await handle.sync();
    await handle.close();
    handle = undefined;

    // Node does not expose portable openat/renameat APIs. Re-check the parent
    // immediately before rename to narrow the remaining directory-swap race.
    // Eliminating that final path-based rename race would require a native
    // descriptor-relative rename primitive; do not weaken these checks as a
    // substitute for one.
    const realParent = await resolveRealPathWithinRoot(realRoot, NodePath.dirname(filePath));
    const realTemporaryPathBeforeRename = await resolveRealPathWithinRoot(realRoot, temporaryPath);
    const temporaryPathStatBeforeRename = await NodeFs.stat(temporaryPath);
    if (
      realParent === null ||
      realTemporaryPathBeforeRename === null ||
      !equivalentLocalPaths(realParent, NodePath.dirname(filePath)) ||
      !equivalentLocalPaths(realTemporaryPathBeforeRename, temporaryPath) ||
      temporaryIdentity === null ||
      temporaryPathStatBeforeRename.dev !== temporaryIdentity.dev ||
      temporaryPathStatBeforeRename.ino !== temporaryIdentity.ino
    ) {
      throw new Error("Write target parent escaped the workspace root.");
    }
    if (expectedVersion !== undefined) {
      const current = await readCurrentFileVersion(workspaceRoot, filePath);
      if (current.version !== expectedVersion) {
        throw new WorkspaceFileConflictError({ cwd: workspaceRoot, relativePath: filePath });
      }
      const finalTargetStat = await NodeFs.stat(filePath, { bigint: true }).catch(
        (cause: unknown) => {
          if (isFileNotFoundError(cause)) {
            throw new WorkspaceFileDeletedError({ cwd: workspaceRoot, relativePath: filePath });
          }
          throw cause;
        },
      );
      if (!sameFileState(current.stat, finalTargetStat)) {
        throw new WorkspaceFileConflictError({ cwd: workspaceRoot, relativePath: filePath });
      }
    }
    if (options?.noClobber) {
      try {
        await NodeFs.link(temporaryPath, filePath);
        await NodeFs.unlink(temporaryPath);
      } catch (cause) {
        // exFAT/FAT32/SMB/FUSE volumes (common on macOS external drives & Windows mounts)
        // reject hardlinks with ENOTSUP/EOPNOTSUPP/EPERM. Re-check lstat and fall back to rename.
        if (!isHardLinkUnsupportedError(cause)) {
          throw cause;
        }
        const alreadyExists = await NodeFs.lstat(filePath).then(
          () => true,
          (statCause: unknown) => {
            if (isFileNotFoundError(statCause)) return false;
            throw statCause;
          },
        );
        if (alreadyExists) {
          const existsError = new Error(
            `EEXIST: file already exists, '${filePath}'`,
          ) as NodeJS.ErrnoException;
          existsError.code = "EEXIST";
          throw existsError;
        }
        await NodeFs.rename(temporaryPath, filePath);
      }
    } else {
      await NodeFs.rename(temporaryPath, filePath);
    }
  } catch (cause) {
    await handle?.close().catch(() => undefined);
    if (temporaryPathValidated) {
      const realTemporaryPath = await resolveRealPathWithinRoot(realRoot, temporaryPath).catch(
        () => null,
      );
      if (realTemporaryPath !== null && equivalentLocalPaths(realTemporaryPath, temporaryPath)) {
        const temporaryPathStat = await NodeFs.stat(temporaryPath).catch(() => null);
        if (
          temporaryPathStat !== null &&
          temporaryIdentity !== null &&
          temporaryPathStat.dev === temporaryIdentity.dev &&
          temporaryPathStat.ino === temporaryIdentity.ino
        ) {
          await NodeFs.unlink(temporaryPath).catch(() => undefined);
        }
      }
    }
    throw cause;
  }
}

// Outcome of canonicalizing a requested path against the workspace root:
// "resolved" means the file exists inside the root, "outside" means it exists
// but escapes the root (rejected), and "missing" means it does not exist (so a
// bare/partial reference can fall back to the workspace index).
type RealPathResolution =
  | { readonly status: "resolved"; readonly realPath: string }
  | { readonly status: "outside" }
  | { readonly status: "missing"; readonly cause: unknown };

export const makeWorkspaceFileSystem = Effect.gen(function* () {
  const path = yield* Path.Path;
  const workspacePaths = yield* WorkspacePaths;
  const workspaceEntries = yield* WorkspaceEntries;

  // Canonicalize a workspace-relative path and classify the outcome. ENOENT is
  // surfaced as "missing" (not a hard failure) so callers can attempt the
  // bare/partial-reference fallback; other realpath failures still error.
  const resolveInRootRealPath = (relativePath: string, absolutePath: string, cwd: string) =>
    Effect.tryPromise({
      try: async (): Promise<RealPathResolution> => {
        try {
          const realPath = await resolveRealPathWithinRoot(cwd, absolutePath);
          return realPath === null ? { status: "outside" } : { status: "resolved", realPath };
        } catch (cause) {
          if (isFileNotFoundError(cause)) {
            return { status: "missing", cause };
          }
          throw cause;
        }
      },
      catch: (cause) =>
        new WorkspaceFileSystemError({
          cwd,
          relativePath,
          operation: "workspaceFileSystem.realpath",
          detail: cause instanceof Error ? cause.message : String(cause),
          cause,
        }),
    });

  const resolveAbsoluteRealPath = (filePath: string, cwd: string) =>
    Effect.tryPromise({
      try: () => NodeFs.realpath(filePath),
      catch: (cause) =>
        new WorkspaceFileSystemError({
          cwd,
          relativePath: filePath,
          operation: "workspaceFileSystem.realpath",
          detail: cause instanceof Error ? cause.message : String(cause),
          cause,
        }),
    });

  const readFile: WorkspaceFileSystemShape["readFile"] = Effect.fn("WorkspaceFileSystem.readFile")(
    function* (input) {
      const maxBytes = input.maxBytes ?? DEFAULT_READ_FILE_MAX_BYTES;
      const requestedPath = input.relativePath.trim();

      let target: { absolutePath: string; relativePath: string };
      let realPath: string;

      if (
        isLocalAbsolutePath(requestedPath, {
          allowWindowsPaths: process.platform === "win32",
        })
      ) {
        const grantedRealPath = resolveLocalPreviewGrantRealPath({ token: input.previewGrant });
        if (!grantedRealPath) {
          return yield* new WorkspacePathOutsideRootError({
            workspaceRoot: input.cwd,
            relativePath: input.relativePath,
          });
        }
        target = {
          absolutePath: path.resolve(requestedPath),
          relativePath: requestedPath,
        };
        realPath = yield* resolveAbsoluteRealPath(target.absolutePath, input.cwd);
        if (realPath !== grantedRealPath) {
          return yield* new WorkspacePathOutsideRootError({
            workspaceRoot: input.cwd,
            relativePath: input.relativePath,
          });
        }
      } else {
        target = yield* workspacePaths.resolveRelativePathWithinRoot({
          workspaceRoot: input.cwd,
          relativePath: input.relativePath,
        });
        let resolution = yield* resolveInRootRealPath(
          input.relativePath,
          target.absolutePath,
          input.cwd,
        );

        // References often carry only a file's basename or a partial tail (e.g.
        // `chatReferences.test.ts` for `apps/web/src/lib/chatReferences.test.ts`),
        // which resolves to a non-existent path under the root. Fall back to a
        // unique match in the tracked workspace index so the in-app viewer can
        // still open it; ambiguous names stay unresolved and surface the error.
        if (resolution.status === "missing") {
          const fallbackRelativePath = yield* workspaceEntries
            .resolveFileBySuffix({ cwd: input.cwd, relativePath: input.relativePath })
            .pipe(
              Effect.mapError(
                (cause) =>
                  new WorkspaceFileSystemError({
                    cwd: input.cwd,
                    relativePath: input.relativePath,
                    operation: "workspaceFileSystem.realpath",
                    detail: cause.message,
                    cause,
                  }),
              ),
            );
          if (fallbackRelativePath !== null) {
            target = yield* workspacePaths.resolveRelativePathWithinRoot({
              workspaceRoot: input.cwd,
              relativePath: fallbackRelativePath,
            });
            resolution = yield* resolveInRootRealPath(
              fallbackRelativePath,
              target.absolutePath,
              input.cwd,
            );
          }
        }

        if (resolution.status === "missing") {
          return yield* new WorkspaceFileSystemError({
            cwd: input.cwd,
            relativePath: input.relativePath,
            operation: "workspaceFileSystem.realpath",
            detail:
              resolution.cause instanceof Error
                ? resolution.cause.message
                : String(resolution.cause),
            cause: resolution.cause,
          });
        }
        if (resolution.status === "outside") {
          return yield* new WorkspacePathOutsideRootError({
            workspaceRoot: input.cwd,
            relativePath: input.relativePath,
          });
        }
        realPath = resolution.realPath;
      }

      // The requested path (not its resolved target) decides whether the file
      // is a symlink, so editors can refuse to write through the link.
      const symlink = yield* Effect.promise(() =>
        NodeFs.lstat(target.absolutePath).then(
          (stat) => stat.isSymbolicLink(),
          () => false,
        ),
      );

      // Stat through the open handle so the size and the bytes come from the
      // same file even if the path is swapped between the two calls.
      const { bytes, fileSize } = yield* Effect.tryPromise({
        try: async () => {
          const handle = await NodeFs.open(realPath, READ_FILE_FLAGS);
          try {
            const fileInfo = await handle.stat();
            if (!fileInfo.isFile()) {
              throw new Error("Path is not a file.");
            }
            const readLength = Math.min(fileInfo.size, maxBytes);
            if (readLength === 0) {
              return { bytes: Buffer.alloc(0), fileSize: fileInfo.size };
            }
            const buffer = Buffer.alloc(readLength);
            const { bytesRead } = await handle.read(buffer, 0, readLength, 0);
            return { bytes: buffer.subarray(0, bytesRead), fileSize: fileInfo.size };
          } finally {
            await handle.close();
          }
        },
        catch: (cause) =>
          new WorkspaceFileSystemError({
            cwd: input.cwd,
            relativePath: input.relativePath,
            operation: "workspaceFileSystem.readFile",
            detail: cause instanceof Error ? cause.message : String(cause),
            cause,
          }),
      });

      if (isBinaryLike(bytes)) {
        return yield* new WorkspaceFileSystemError({
          cwd: input.cwd,
          relativePath: input.relativePath,
          operation: "workspaceFileSystem.readFile",
          detail: "File appears to be binary.",
        });
      }

      if (fileSize > bytes.length) {
        return {
          relativePath: target.relativePath,
          contents: bytes.toString("utf8"),
          truncated: true,
          version: null,
          encoding: null,
          lineEnding: null,
          symlink,
        };
      }

      const hasUtf8Bom = bytes.length >= UTF8_BOM.length && bytes.subarray(0, 3).equals(UTF8_BOM);
      const textBytes = hasUtf8Bom ? bytes.subarray(UTF8_BOM.length) : bytes;
      let decodedContents: string;
      try {
        decodedContents = new TextDecoder("utf-8", { fatal: true }).decode(textBytes);
      } catch (cause) {
        return yield* new WorkspaceFileSystemError({
          cwd: input.cwd,
          relativePath: input.relativePath,
          operation: "workspaceFileSystem.readFile",
          detail: "File encoding is not supported for text editing.",
          cause,
        });
      }
      const lineEnding = detectLineEnding(decodedContents);

      return {
        relativePath: target.relativePath,
        contents: normalizeLineEndings(decodedContents),
        truncated: false,
        version: fileVersion(bytes),
        encoding: hasUtf8Bom ? "utf8-bom" : "utf8",
        lineEnding,
        symlink,
      };
    },
  );

  const writeFile: WorkspaceFileSystemShape["writeFile"] = Effect.fn(
    "WorkspaceFileSystem.writeFile",
  )(function* (input) {
    const target = yield* workspacePaths.resolveRelativePathWithinRoot({
      workspaceRoot: input.cwd,
      relativePath: input.relativePath,
    });

    const guardedWrite = input.expectedVersion !== undefined;
    // Any save that knows the file's format re-encodes with it, so an
    // unguarded overwrite keeps CRLF/BOM files in their original shape too.
    const textFormat =
      input.encoding !== undefined && input.lineEnding !== undefined && input.lineEnding !== "mixed"
        ? { encoding: input.encoding, lineEnding: input.lineEnding }
        : null;
    if (guardedWrite && textFormat === null) {
      return yield* new WorkspaceFileSystemError({
        cwd: input.cwd,
        relativePath: input.relativePath,
        operation: "workspaceFileSystem.writeFile",
        detail: "Guarded text saves require a supported encoding and consistent line endings.",
      });
    }
    const bytes = textFormat
      ? encodeWorkspaceText(input.contents, textFormat.encoding, textFormat.lineEnding)
      : Buffer.from(input.contents, "utf8");
    if (guardedWrite && bytes.length > DEFAULT_READ_FILE_MAX_BYTES) {
      return yield* new WorkspaceFileSystemError({
        cwd: input.cwd,
        relativePath: input.relativePath,
        operation: "workspaceFileSystem.writeFile",
        detail: "The edited file is too large to save from Explorer.",
      });
    }

    yield* Effect.tryPromise({
      try: async () => {
        const initialRealTarget = guardedWrite
          ? await resolveRealPathWithinRoot(input.cwd, target.absolutePath).catch(
              (cause: unknown) => {
                if (isFileNotFoundError(cause)) {
                  throw new WorkspaceFileDeletedError({
                    cwd: input.cwd,
                    relativePath: input.relativePath,
                  });
                }
                throw cause;
              },
            )
          : await prepareRealPathForWriteWithinRoot(input.cwd, target.absolutePath);
        if (initialRealTarget === null) {
          return "outside" as const;
        }

        // Re-resolve after parent creation so existing targets and any links
        // introduced concurrently are canonicalized before replacement.
        const finalRealTarget = await resolveRealPathForCreateWithinRoot(
          input.cwd,
          target.absolutePath,
        );
        if (finalRealTarget === null) {
          return "outside" as const;
        }

        await writeFileAtomically(input.cwd, finalRealTarget, bytes, input.expectedVersion);
        return "written" as const;
      },
      catch: (cause) => {
        if (
          cause instanceof WorkspaceFileConflictError ||
          cause instanceof WorkspaceFileDeletedError
        ) {
          return cause;
        }
        return new WorkspaceFileSystemError({
          cwd: input.cwd,
          relativePath: input.relativePath,
          operation: "workspaceFileSystem.writeFile",
          detail: cause instanceof Error ? cause.message : String(cause),
          cause,
        });
      },
    }).pipe(
      Effect.flatMap((result) =>
        result === "outside"
          ? Effect.fail(
              new WorkspacePathOutsideRootError({
                workspaceRoot: input.cwd,
                relativePath: input.relativePath,
              }),
            )
          : Effect.void,
      ),
    );
    yield* workspaceEntries.invalidate(input.cwd);
    return { relativePath: target.relativePath, version: fileVersion(bytes) };
  });

  // Files dropped into the Explorer. Each candidate name goes through the same
  // lexical and real-path containment as writeFile, and is published with
  // link(2) so a file that appears concurrently is never replaced.
  const uploadFile: WorkspaceFileSystemShape["uploadFile"] = Effect.fn(
    "WorkspaceFileSystem.uploadFile",
  )(function* (input) {
    const fail = (detail: string) =>
      new WorkspaceFileSystemError({
        cwd: input.cwd,
        relativePath: input.name,
        operation: "workspaceFileSystem.uploadFile",
        detail,
      });
    if (!isPlainUploadFileName(input.name)) {
      return yield* fail("The upload name must be a file name, not a path.");
    }
    const directory = input.directory?.trim().replace(/^\/+|\/+$/gu, "") || null;
    for (const candidate of uploadFileNameCandidates(input.name)) {
      const target = yield* workspacePaths.resolveRelativePathWithinRoot({
        workspaceRoot: input.cwd,
        relativePath: directory ? `${directory}/${candidate}` : candidate,
      });
      const outcome = yield* Effect.tryPromise({
        try: async () => {
          if (
            await NodeFs.lstat(target.absolutePath).then(
              () => true,
              () => false,
            )
          ) {
            return "taken" as const;
          }
          const prepared = await prepareRealPathForWriteWithinRoot(input.cwd, target.absolutePath);
          const realTarget =
            prepared === null
              ? null
              : await resolveRealPathForCreateWithinRoot(input.cwd, target.absolutePath);
          if (realTarget === null) return "outside" as const;
          try {
            await writeFileAtomically(input.cwd, realTarget, input.bytes, undefined, {
              noClobber: true,
            });
          } catch (cause) {
            if ((cause as NodeJS.ErrnoException | null)?.code === "EEXIST") return "taken" as const;
            throw cause;
          }
          return "written" as const;
        },
        catch: (cause) =>
          new WorkspaceFileSystemError({
            cwd: input.cwd,
            relativePath: target.relativePath,
            operation: "workspaceFileSystem.uploadFile",
            detail: cause instanceof Error ? cause.message : String(cause),
            cause,
          }),
      });
      if (outcome === "outside") {
        return yield* new WorkspacePathOutsideRootError({
          workspaceRoot: input.cwd,
          relativePath: target.relativePath,
        });
      }
      if (outcome === "written") {
        yield* workspaceEntries.invalidate(input.cwd);
        return { relativePath: target.relativePath };
      }
    }
    return yield* fail(`Too many files are already named like ${input.name}.`);
  });

  // Explorer "New File" / "New Folder". Missing parent folders are created
  // inside the root; an existing entry at the path is an error, never replaced.
  const createEntry: WorkspaceFileSystemShape["createEntry"] = Effect.fn(
    "WorkspaceFileSystem.createEntry",
  )(function* (input) {
    const target = yield* workspacePaths.resolveRelativePathWithinRoot({
      workspaceRoot: input.cwd,
      relativePath: input.relativePath,
    });
    const outcome = yield* Effect.tryPromise({
      try: async () => {
        const prepared = await prepareRealPathForWriteWithinRoot(input.cwd, target.absolutePath);
        const realTarget =
          prepared === null
            ? null
            : await resolveRealPathForCreateWithinRoot(input.cwd, target.absolutePath);
        if (realTarget === null) return "outside" as const;
        try {
          if (input.kind === "directory") {
            await NodeFs.mkdir(realTarget);
          } else {
            await writeFileAtomically(input.cwd, realTarget, new Uint8Array(), undefined, {
              noClobber: true,
            });
          }
        } catch (cause) {
          if ((cause as NodeJS.ErrnoException | null)?.code === "EEXIST") return "exists" as const;
          throw cause;
        }
        return "created" as const;
      },
      catch: (cause) =>
        new WorkspaceFileSystemError({
          cwd: input.cwd,
          relativePath: target.relativePath,
          operation: "workspaceFileSystem.createEntry",
          detail: cause instanceof Error ? cause.message : String(cause),
          cause,
        }),
    });
    if (outcome === "outside") {
      return yield* new WorkspacePathOutsideRootError({
        workspaceRoot: input.cwd,
        relativePath: target.relativePath,
      });
    }
    if (outcome === "exists") {
      return yield* new WorkspaceFileSystemError({
        cwd: input.cwd,
        relativePath: target.relativePath,
        operation: "workspaceFileSystem.createEntry",
        detail: `${target.relativePath} already exists.`,
      });
    }
    yield* workspaceEntries.invalidate(input.cwd);
    return { relativePath: target.relativePath };
  });

  // Explorer "Delete". The parent folder is canonicalized inside the root and
  // the entry itself is never followed: a link is removed, not its target,
  // and a folder goes with its contents (links inside are removed as links).
  const deleteEntry: WorkspaceFileSystemShape["deleteEntry"] = Effect.fn(
    "WorkspaceFileSystem.deleteEntry",
  )(function* (input) {
    const target = yield* workspacePaths.resolveRelativePathWithinRoot({
      workspaceRoot: input.cwd,
      relativePath: input.relativePath,
    });
    const outcome = yield* Effect.tryPromise({
      try: async () => {
        const realParent = await resolveRealPathWithinRoot(
          input.cwd,
          NodePath.dirname(target.absolutePath),
        );
        if (realParent === null) return "outside" as const;
        const entryPath = NodePath.join(realParent, NodePath.basename(target.absolutePath));
        const stat = await NodeFs.lstat(entryPath);
        if (stat.isDirectory()) {
          await NodeFs.rm(entryPath, { recursive: true });
          return "directory" as const;
        }
        await NodeFs.unlink(entryPath);
        return "file" as const;
      },
      catch: (cause) =>
        new WorkspaceFileSystemError({
          cwd: input.cwd,
          relativePath: target.relativePath,
          operation: "workspaceFileSystem.deleteEntry",
          detail: isFileNotFoundError(cause)
            ? `${target.relativePath} no longer exists.`
            : cause instanceof Error
              ? cause.message
              : String(cause),
          cause,
        }),
    });
    if (outcome === "outside") {
      return yield* new WorkspacePathOutsideRootError({
        workspaceRoot: input.cwd,
        relativePath: target.relativePath,
      });
    }
    yield* workspaceEntries.invalidate(input.cwd);
    return { relativePath: target.relativePath, kind: outcome };
  });

  // Explorer drag-and-drop move and "Rename". Like delete, the source's parent
  // is canonicalized inside the root and the entry itself is never followed, so
  // a link moves as a link. The destination folder is canonicalized too; an
  // existing entry there is never replaced, and a folder never moves into itself.
  const relocateEntry = Effect.fn("WorkspaceFileSystem.relocateEntry")(function* (input: {
    readonly cwd: string;
    readonly relativePath: string;
    /** Workspace-relative folder, "" for the root; null keeps the entry's own folder. */
    readonly destinationDirectory: string | null;
    /** New plain name; null keeps the current one. */
    readonly newName: string | null;
    readonly operation: string;
  }) {
    const source = yield* workspacePaths.resolveRelativePathWithinRoot({
      workspaceRoot: input.cwd,
      relativePath: input.relativePath,
    });
    const fail = (detail: string, cause?: unknown) =>
      new WorkspaceFileSystemError({
        cwd: input.cwd,
        relativePath: source.relativePath,
        operation: input.operation,
        detail,
        ...(cause === undefined ? {} : { cause }),
      });
    const sourceName = NodePath.basename(source.absolutePath);
    if (input.newName !== null && !isPlainUploadFileName(input.newName)) {
      return yield* fail(`${input.newName} is not a valid name.`);
    }
    const name = input.newName ?? sourceName;
    const destinationDirectory = (
      input.destinationDirectory ?? NodePath.posix.dirname(source.relativePath)
    )
      .trim()
      .replace(/^\.$/u, "")
      .replace(/^\/+|\/+$/gu, "");
    const destination = destinationDirectory
      ? yield* workspacePaths.resolveRelativePathWithinRoot({
          workspaceRoot: input.cwd,
          relativePath: destinationDirectory,
        })
      : null;
    const destinationLabel = destination?.relativePath ?? "the workspace root";
    const outcome = yield* Effect.tryPromise({
      try: async () => {
        const realDestination = await resolveRealPathWithinRoot(
          input.cwd,
          destination?.absolutePath ?? input.cwd,
        ).catch((cause: unknown) => {
          if (isFileNotFoundError(cause)) return "missing" as const;
          throw cause;
        });
        if (realDestination === "missing") return { status: "missing-destination" } as const;
        const realParent = await resolveRealPathWithinRoot(
          input.cwd,
          NodePath.dirname(source.absolutePath),
        );
        if (realParent === null || realDestination === null) return { status: "outside" } as const;
        const sourcePath = NodePath.join(realParent, sourceName);
        const sourceStat = await NodeFs.lstat(sourcePath);
        const kind = sourceStat.isDirectory() ? ("directory" as const) : ("file" as const);
        if (!(await NodeFs.stat(realDestination)).isDirectory()) {
          return { status: "not-directory" } as const;
        }
        if (kind === "directory" && isContainedPath(sourcePath, realDestination)) {
          return { status: "into-itself" } as const;
        }
        const targetPath = NodePath.join(realDestination, name);
        if (targetPath === sourcePath) return { status: "moved", kind } as const;
        // lstat, so a dangling link at the destination also counts as taken. On a
        // case-insensitive disk a case-only rename finds the entry itself.
        const taken = await NodeFs.lstat(targetPath).then(
          (targetStat) => targetStat.dev !== sourceStat.dev || targetStat.ino !== sourceStat.ino,
          (cause: unknown) => {
            if (isFileNotFoundError(cause)) return false;
            throw cause;
          },
        );
        if (taken) return { status: "exists" } as const;
        // Node has no renameat2(RENAME_NOREPLACE): the check above narrows, but
        // cannot close, the window in which another process creates the target.
        await NodeFs.rename(sourcePath, targetPath);
        return { status: "moved", kind } as const;
      },
      catch: (cause) =>
        fail(
          isFileNotFoundError(cause)
            ? `${source.relativePath} no longer exists.`
            : (cause as NodeJS.ErrnoException | null)?.code === "EXDEV"
              ? `${source.relativePath} cannot be moved to another disk.`
              : errorDetail(cause),
          cause,
        ),
    });
    switch (outcome.status) {
      case "outside":
        return yield* new WorkspacePathOutsideRootError({
          workspaceRoot: input.cwd,
          relativePath: destination?.relativePath ?? source.relativePath,
        });
      case "missing-destination":
        return yield* fail(`${destinationLabel} no longer exists.`);
      case "not-directory":
        return yield* fail(`${destinationLabel} is not a folder.`);
      case "into-itself":
        return yield* fail(`${source.relativePath} cannot be moved into itself.`);
      case "exists":
        return yield* fail(`${name} already exists in ${destinationLabel}.`);
      case "moved":
        break;
    }
    yield* workspaceEntries.invalidate(input.cwd);
    return {
      relativePath: destination ? `${destination.relativePath}/${name}` : name,
      kind: outcome.kind,
    };
  });

  const moveEntry: WorkspaceFileSystemShape["moveEntry"] = (input) =>
    relocateEntry({
      cwd: input.cwd,
      relativePath: input.relativePath,
      destinationDirectory: input.destinationDirectory,
      newName: null,
      operation: "workspaceFileSystem.moveEntry",
    });

  const renameEntry: WorkspaceFileSystemShape["renameEntry"] = (input) =>
    relocateEntry({
      cwd: input.cwd,
      relativePath: input.relativePath,
      destinationDirectory: null,
      newName: input.newName,
      operation: "workspaceFileSystem.renameEntry",
    });

  // Explorer "Download". The regular-file check runs on the opened descriptor,
  // which the returned stream then reads, so a swapped path cannot redirect it.
  const openFileForDownload: WorkspaceFileSystemShape["openFileForDownload"] = Effect.fn(
    "WorkspaceFileSystem.openFileForDownload",
  )(function* (input) {
    const requestedRelativePath = input.relativePath.trim();
    const isRootFolderDownload = requestedRelativePath === "" || requestedRelativePath === ".";
    const target = isRootFolderDownload
      ? {
          absolutePath: path.resolve(input.cwd),
          relativePath: ".",
        }
      : yield* workspacePaths.resolveRelativePathWithinRoot({
          workspaceRoot: input.cwd,
          relativePath: input.relativePath,
        });
    const fail = (detail: string, cause: unknown) =>
      new WorkspaceFileSystemError({
        cwd: input.cwd,
        relativePath: target.relativePath,
        operation: "workspaceFileSystem.openFileForDownload",
        detail,
        cause,
      });
    const opened = yield* Effect.tryPromise({
      try: async () => {
        const realPath = await resolveRealPathWithinRoot(input.cwd, target.absolutePath);
        if (realPath === null) return null;
        if ((await NodeFs.stat(realPath)).isDirectory()) {
          return { folder: await listFolderForDownload(realPath, target.relativePath) };
        }
        const handle = await NodeFs.open(realPath, READ_FILE_FLAGS);
        try {
          const stat = await handle.stat();
          if (!stat.isFile()) {
            throw new Error(`${target.relativePath} is not a regular file.`);
          }
          return { handle, sizeBytes: stat.size };
        } catch (cause) {
          await handle.close();
          throw cause;
        }
      },
      catch: (cause) =>
        fail(
          isFileNotFoundError(cause)
            ? `${target.relativePath} no longer exists.`
            : errorDetail(cause),
          cause,
        ),
    });
    if (opened === null) {
      return yield* new WorkspacePathOutsideRootError({
        workspaceRoot: input.cwd,
        relativePath: target.relativePath,
      });
    }
    if ("folder" in opened) {
      const rawFolderName = NodePath.basename(target.absolutePath).replace(/[:\\/]+/g, "");
      const folderName =
        rawFolderName.length > 0 && rawFolderName !== "." ? rawFolderName : "workspace";
      return {
        fileName: `${folderName}.zip`,
        sizeBytes: null,
        contentType: "application/zip",
        stream: Stream.fromAsyncIterable(
          zipArchiveChunks(
            opened.folder.map((file) => ({
              name: `${folderName}/${file.relativePath}`,
              chunks: createReadStream(file.absolutePath),
            })),
          ),
          (cause) => fail(errorDetail(cause), cause),
        ),
      };
    }
    return {
      fileName: NodePath.basename(target.absolutePath),
      sizeBytes: opened.sizeBytes,
      contentType: "application/octet-stream",
      stream: Stream.fromAsyncIterable(
        opened.handle.createReadStream({ autoClose: true }),
        (cause) => fail(errorDetail(cause), cause),
      ),
    };
  });

  return {
    readFile,
    writeFile,
    createEntry,
    deleteEntry,
    moveEntry,
    renameEntry,
    uploadFile,
    openFileForDownload,
  } satisfies WorkspaceFileSystemShape;
});

export const WorkspaceFileSystemLive = Layer.effect(WorkspaceFileSystem, makeWorkspaceFileSystem);
