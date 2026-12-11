// Covers confined workspace previews and version-checked saves using real files.
// Special-file cases protect native I/O workers from uninterruptible FIFO opens.
import * as NodeFs from "node:fs/promises";
import { closeSync, constants, openSync } from "node:fs";
import { execProcessFile } from "@saint/shared/processRuntime";

import * as NodeServices from "@effect/platform-node/NodeServices";
import { describe, expect } from "vitest";
import { it, live } from "@effect/vitest";
import { Effect, FileSystem, Layer, Option, Path } from "effect";

import { createLocalPreviewGrant } from "../../localImageFiles";
import { WorkspaceEntries } from "../Services/WorkspaceEntries";
import { WorkspaceFileSystem } from "../Services/WorkspaceFileSystem";
import { WorkspaceEntriesLive } from "./WorkspaceEntries";
import { WorkspaceFileSystemLive } from "./WorkspaceFileSystem";
import { WorkspacePathsLive } from "./WorkspacePaths";

const WorkspaceLayer = Layer.mergeAll(
  WorkspacePathsLive,
  WorkspaceEntriesLive,
  WorkspaceFileSystemLive.pipe(
    Layer.provide(WorkspacePathsLive),
    Layer.provide(WorkspaceEntriesLive),
  ),
);

const TestLayer = Layer.empty.pipe(
  Layer.provideMerge(WorkspaceLayer),
  Layer.provideMerge(NodeServices.layer),
);

const makeTempDir = Effect.gen(function* () {
  const fileSystem = yield* FileSystem.FileSystem;
  return yield* fileSystem.makeTempDirectoryScoped({ prefix: "saint-workspace-files-" });
});

const writeTextFile = Effect.fn(function* (cwd: string, relativePath: string, contents = "") {
  const fileSystem = yield* FileSystem.FileSystem;
  const path = yield* Path.Path;
  const absolutePath = path.join(cwd, relativePath);
  yield* fileSystem
    .makeDirectory(path.dirname(absolutePath), { recursive: true })
    .pipe(Effect.orDie);
  yield* fileSystem.writeFileString(absolutePath, contents).pipe(Effect.orDie);
});

const makeDirectorySymlink = (target: string, linkPath: string) =>
  NodeFs.symlink(target, linkPath, process.platform === "win32" ? "junction" : "dir");

it.layer(TestLayer)("WorkspaceFileSystemLive", (it) => {
  describe.skipIf(process.platform === "win32")("named pipe rejection", () => {
    for (const operation of ["read", "guarded save"] as const) {
      live(`rejects a ${operation} of a named pipe without waiting for a writer`, () =>
        Effect.gen(function* () {
          const service = yield* WorkspaceFileSystem;
          const cwd = yield* makeTempDir;
          const fifo = `${cwd}/pipe.txt`;
          yield* Effect.promise(
            () =>
              new Promise<void>((resolve, reject) => {
                execProcessFile("mkfifo", [fifo], { timeout: 1000 }, (error) =>
                  error ? reject(error) : resolve(),
                );
              }),
          );
          const request: Effect.Effect<unknown, unknown> =
            operation === "read"
              ? service.readFile({ cwd, relativePath: "pipe.txt" })
              : service.writeFile({
                  cwd,
                  relativePath: "pipe.txt",
                  contents: "edited",
                  expectedVersion: `sha256:${"0".repeat(64)}`,
                  encoding: "utf8",
                  lineEnding: "lf",
                });
          const result = yield* request.pipe(
            Effect.exit,
            Effect.timeoutOption("1 second"),
            // Even the broken implementation must release its native open before test cleanup.
            Effect.ensuring(
              Effect.sync(() => {
                const writer = openSync(fifo, constants.O_RDWR | constants.O_NONBLOCK);
                closeSync(writer);
              }),
            ),
          );
          expect(Option.isSome(result)).toBe(true);
          if (Option.isSome(result)) {
            expect(result.value._tag).toBe("Failure");
            if (result.value._tag === "Failure")
              expect(String(result.value.cause)).toContain("Path is not a file");
          }
        }).pipe(Effect.provide(TestLayer)),
      );
    }
  });
  describe("readFile", () => {
    it.effect("reads files relative to the workspace root", () =>
      Effect.gen(function* () {
        const workspaceFileSystem = yield* WorkspaceFileSystem;
        const cwd = yield* makeTempDir;
        yield* writeTextFile(cwd, "src/app.ts", "export const value = 1;\n");

        const result = yield* workspaceFileSystem.readFile({
          cwd,
          relativePath: "src/app.ts",
        });

        expect(result).toMatchObject({
          relativePath: "src/app.ts",
          contents: "export const value = 1;\n",
          truncated: false,
          encoding: "utf8",
          lineEnding: "lf",
          symlink: false,
        });
        expect(result.version).toMatch(/^sha256:[0-9a-f]{64}$/);
      }),
    );

    it.effect("returns a truncated prefix for large files", () =>
      Effect.gen(function* () {
        const workspaceFileSystem = yield* WorkspaceFileSystem;
        const cwd = yield* makeTempDir;
        yield* writeTextFile(cwd, "large.txt", "abcdef");

        const result = yield* workspaceFileSystem.readFile({
          cwd,
          relativePath: "large.txt",
          maxBytes: 3,
        });

        expect(result).toEqual({
          relativePath: "large.txt",
          contents: "abc",
          truncated: true,
          version: null,
          encoding: null,
          lineEnding: null,
          symlink: false,
        });
      }),
    );

    it.effect("refuses binary files instead of exposing them as editable text", () =>
      Effect.gen(function* () {
        const workspaceFileSystem = yield* WorkspaceFileSystem;
        const path = yield* Path.Path;
        const cwd = yield* makeTempDir;
        yield* Effect.promise(() =>
          NodeFs.writeFile(path.join(cwd, "binary.dat"), Buffer.from([0x01, 0x00, 0x02])),
        );

        const error = yield* workspaceFileSystem
          .readFile({ cwd, relativePath: "binary.dat" })
          .pipe(Effect.flip);

        expect(error.message).toContain("File appears to be binary");
      }),
    );

    it.effect(
      "reads granted absolute local file paths without remapping them to the workspace",
      () =>
        Effect.gen(function* () {
          const workspaceFileSystem = yield* WorkspaceFileSystem;
          const path = yield* Path.Path;
          const cwd = yield* makeTempDir;
          const outside = yield* makeTempDir;
          yield* writeTextFile(outside, "Downloads/report.txt", "local file\n");
          const absolutePath = path.join(outside, "Downloads/report.txt");
          const grant = yield* Effect.promise(() =>
            createLocalPreviewGrant({ requestedPath: absolutePath }),
          );

          const result = yield* workspaceFileSystem.readFile({
            cwd,
            relativePath: absolutePath,
            previewGrant: grant.grant,
          });

          expect(result).toMatchObject({
            relativePath: absolutePath,
            contents: "local file\n",
            truncated: false,
            encoding: "utf8",
            lineEnding: "lf",
          });
          expect(result.version).toMatch(/^sha256:[0-9a-f]{64}$/);
        }),
    );

    it.effect("rejects absolute local file paths without a preview grant", () =>
      Effect.gen(function* () {
        const workspaceFileSystem = yield* WorkspaceFileSystem;
        const path = yield* Path.Path;
        const cwd = yield* makeTempDir;
        const outside = yield* makeTempDir;
        yield* writeTextFile(outside, "Downloads/report.txt", "local file\n");
        const absolutePath = path.join(outside, "Downloads/report.txt");

        const error = yield* workspaceFileSystem
          .readFile({
            cwd,
            relativePath: absolutePath,
          })
          .pipe(Effect.flip);

        expect(error.message).toContain(
          `Workspace file path must be relative to the project root: ${absolutePath}`,
        );
      }),
    );

    it.effect("resolves a bare filename to its unique nested file", () =>
      Effect.gen(function* () {
        const workspaceFileSystem = yield* WorkspaceFileSystem;
        const cwd = yield* makeTempDir;
        yield* writeTextFile(
          cwd,
          "apps/web/src/lib/chatReferences.test.ts",
          "export const v = 1;\n",
        );

        const result = yield* workspaceFileSystem.readFile({
          cwd,
          relativePath: "chatReferences.test.ts",
        });

        expect(result).toMatchObject({
          relativePath: "apps/web/src/lib/chatReferences.test.ts",
          contents: "export const v = 1;\n",
          truncated: false,
          encoding: "utf8",
          lineEnding: "lf",
        });
        expect(result.version).toMatch(/^sha256:[0-9a-f]{64}$/);
      }),
    );

    it.effect("resolves a partial path tail to its unique nested file", () =>
      Effect.gen(function* () {
        const workspaceFileSystem = yield* WorkspaceFileSystem;
        const cwd = yield* makeTempDir;
        yield* writeTextFile(cwd, "apps/web/src/lib/chatReferences.ts", "export const v = 2;\n");

        const result = yield* workspaceFileSystem.readFile({
          cwd,
          relativePath: "lib/chatReferences.ts",
        });

        expect(result.relativePath).toBe("apps/web/src/lib/chatReferences.ts");
        expect(result.contents).toBe("export const v = 2;\n");
      }),
    );

    it.effect("does not resolve an ambiguous basename to a single file", () =>
      Effect.gen(function* () {
        const workspaceFileSystem = yield* WorkspaceFileSystem;
        const cwd = yield* makeTempDir;
        yield* writeTextFile(cwd, "a/index.ts", "export const a = 1;\n");
        yield* writeTextFile(cwd, "b/index.ts", "export const b = 1;\n");

        const error = yield* workspaceFileSystem
          .readFile({ cwd, relativePath: "index.ts" })
          .pipe(Effect.flip);

        expect(error.message).toContain("ENOENT");
      }),
    );

    it.effect("rejects reads outside the workspace root", () =>
      Effect.gen(function* () {
        const workspaceFileSystem = yield* WorkspaceFileSystem;
        const cwd = yield* makeTempDir;

        const error = yield* workspaceFileSystem
          .readFile({ cwd, relativePath: "../escape.md" })
          .pipe(Effect.flip);

        expect(error.message).toContain(
          "Workspace file path must be relative to the project root: ../escape.md",
        );
      }),
    );

    it.effect("rejects symlinks that escape the workspace root", () =>
      Effect.gen(function* () {
        const workspaceFileSystem = yield* WorkspaceFileSystem;
        const path = yield* Path.Path;
        const cwd = yield* makeTempDir;
        const outside = yield* makeTempDir;
        yield* writeTextFile(outside, "secret.txt", "top secret\n");
        let relativePath = "innocent.txt";
        yield* Effect.promise(async () => {
          try {
            await NodeFs.symlink(path.join(outside, "secret.txt"), path.join(cwd, "innocent.txt"));
          } catch (error) {
            if (process.platform !== "win32" || (error as NodeJS.ErrnoException).code !== "EPERM") {
              throw error;
            }
            await makeDirectorySymlink(outside, path.join(cwd, "innocent"));
            relativePath = "innocent/secret.txt";
          }
        });

        const error = yield* workspaceFileSystem.readFile({ cwd, relativePath }).pipe(Effect.flip);

        expect(error.message).toContain(
          `Workspace file path must be relative to the project root: ${relativePath}`,
        );
      }),
    );

    it.effect("follows symlinks that resolve inside the workspace root", () =>
      Effect.gen(function* () {
        const workspaceFileSystem = yield* WorkspaceFileSystem;
        const path = yield* Path.Path;
        const cwd = yield* makeTempDir;
        yield* writeTextFile(cwd, "src/app.ts", "export const value = 1;\n");
        let relativePath = "alias.ts";
        let usedFileSymlink = true;
        yield* Effect.promise(async () => {
          try {
            await NodeFs.symlink(path.join(cwd, "src/app.ts"), path.join(cwd, "alias.ts"));
          } catch (error) {
            if (process.platform !== "win32" || (error as NodeJS.ErrnoException).code !== "EPERM") {
              throw error;
            }
            await makeDirectorySymlink(path.join(cwd, "src"), path.join(cwd, "alias"));
            relativePath = "alias/app.ts";
            usedFileSymlink = false;
          }
        });

        const result = yield* workspaceFileSystem.readFile({ cwd, relativePath });

        expect(result.contents).toBe("export const value = 1;\n");
        expect(result.truncated).toBe(false);
        if (usedFileSymlink) {
          expect(result.symlink).toBe(true);
        }
      }),
    );
  });

  describe("writeFile", () => {
    it.effect("writes files relative to the workspace root", () =>
      Effect.gen(function* () {
        const workspaceFileSystem = yield* WorkspaceFileSystem;
        const cwd = yield* makeTempDir;
        const fileSystem = yield* FileSystem.FileSystem;
        const path = yield* Path.Path;

        const result = yield* workspaceFileSystem.writeFile({
          cwd,
          relativePath: "plans/effect-rpc.md",
          contents: "# Plan\n",
        });
        const saved = yield* fileSystem
          .readFileString(path.join(cwd, "plans/effect-rpc.md"))
          .pipe(Effect.orDie);

        expect(result.relativePath).toBe("plans/effect-rpc.md");
        expect(result.version).toMatch(/^sha256:[0-9a-f]{64}$/);
        expect(saved).toBe("# Plan\n");
      }),
    );

    it.effect("overwrites unconditionally when no version guard is supplied", () =>
      Effect.gen(function* () {
        const workspaceFileSystem = yield* WorkspaceFileSystem;
        const cwd = yield* makeTempDir;
        const fileSystem = yield* FileSystem.FileSystem;
        const path = yield* Path.Path;
        yield* writeTextFile(cwd, "src/app.ts", "changed by someone else\n");

        yield* workspaceFileSystem.writeFile({
          cwd,
          relativePath: "src/app.ts",
          contents: "mine\n",
        });

        const saved = yield* fileSystem
          .readFileString(path.join(cwd, "src/app.ts"))
          .pipe(Effect.orDie);
        expect(saved).toBe("mine\n");
      }),
    );

    it.effect("re-encodes an unguarded overwrite with the supplied format", () =>
      Effect.gen(function* () {
        const workspaceFileSystem = yield* WorkspaceFileSystem;
        const cwd = yield* makeTempDir;
        const fileSystem = yield* FileSystem.FileSystem;
        const path = yield* Path.Path;
        yield* writeTextFile(cwd, "src/app.ts", "changed by someone else\r\n");

        yield* workspaceFileSystem.writeFile({
          cwd,
          relativePath: "src/app.ts",
          contents: "mine\nagain\n",
          encoding: "utf8-bom",
          lineEnding: "crlf",
        });

        const saved = yield* fileSystem.readFile(path.join(cwd, "src/app.ts")).pipe(Effect.orDie);
        expect(Buffer.from(saved).toString("utf8")).toBe("\uFEFFmine\r\nagain\r\n");
      }),
    );

    it.effect("safely saves the loaded version while preserving UTF-8 BOM and CRLF", () =>
      Effect.gen(function* () {
        const workspaceFileSystem = yield* WorkspaceFileSystem;
        const path = yield* Path.Path;
        const cwd = yield* makeTempDir;
        const absolutePath = path.join(cwd, "notes.txt");
        yield* Effect.promise(() =>
          NodeFs.writeFile(
            absolutePath,
            Buffer.from([0xef, 0xbb, 0xbf, ...Buffer.from("one\r\ntwo\r\n")]),
          ),
        );

        const loaded = yield* workspaceFileSystem.readFile({ cwd, relativePath: "notes.txt" });
        expect(loaded).toMatchObject({
          contents: "one\ntwo\n",
          encoding: "utf8-bom",
          lineEnding: "crlf",
          truncated: false,
        });

        const saved = yield* workspaceFileSystem.writeFile({
          cwd,
          relativePath: loaded.relativePath,
          contents: "one edited\ntwo\n",
          expectedVersion: loaded.version!,
          encoding: loaded.encoding!,
          lineEnding: loaded.lineEnding!,
        });
        const savedBytes = yield* Effect.promise(() => NodeFs.readFile(absolutePath));

        expect(saved.version).toMatch(/^sha256:[0-9a-f]{64}$/);
        expect(saved.version).not.toBe(loaded.version);
        expect(savedBytes.subarray(0, 3)).toEqual(Buffer.from([0xef, 0xbb, 0xbf]));
        expect(savedBytes.subarray(3).toString("utf8")).toBe("one edited\r\ntwo\r\n");
      }),
    );

    it.effect("refuses a guarded save when the file changed after loading", () =>
      Effect.gen(function* () {
        const workspaceFileSystem = yield* WorkspaceFileSystem;
        const path = yield* Path.Path;
        const cwd = yield* makeTempDir;
        const absolutePath = path.join(cwd, "shared.txt");
        yield* writeTextFile(cwd, "shared.txt", "loaded\n");
        const loaded = yield* workspaceFileSystem.readFile({ cwd, relativePath: "shared.txt" });
        yield* Effect.promise(() => NodeFs.writeFile(absolutePath, "agent!\n"));

        const error = yield* workspaceFileSystem
          .writeFile({
            cwd,
            relativePath: loaded.relativePath,
            contents: "manual edit\n",
            expectedVersion: loaded.version!,
            encoding: loaded.encoding!,
            lineEnding: loaded.lineEnding!,
          })
          .pipe(Effect.flip);

        expect(error._tag).toBe("WorkspaceFileConflictError");
        expect(error.message).toContain("changed on disk");
        expect(yield* Effect.promise(() => NodeFs.readFile(absolutePath, "utf8"))).toBe("agent!\n");
      }),
    );

    it.effect("refuses a guarded save when the loaded file was deleted", () =>
      Effect.gen(function* () {
        const workspaceFileSystem = yield* WorkspaceFileSystem;
        const path = yield* Path.Path;
        const cwd = yield* makeTempDir;
        const absolutePath = path.join(cwd, "removed.txt");
        yield* writeTextFile(cwd, "removed.txt", "loaded\n");
        const loaded = yield* workspaceFileSystem.readFile({ cwd, relativePath: "removed.txt" });
        yield* Effect.promise(() => NodeFs.unlink(absolutePath));

        const error = yield* workspaceFileSystem
          .writeFile({
            cwd,
            relativePath: loaded.relativePath,
            contents: "manual edit\n",
            expectedVersion: loaded.version!,
            encoding: loaded.encoding!,
            lineEnding: loaded.lineEnding!,
          })
          .pipe(Effect.flip);

        expect(error._tag).toBe("WorkspaceFileDeletedError");
        expect(error.message).toContain("removed from disk");
        expect(yield* Effect.promise(() => NodeFs.stat(absolutePath).catch(() => null))).toBeNull();
      }),
    );

    it.effect("surfaces permission failures from guarded saves", () =>
      Effect.gen(function* () {
        if (process.platform === "win32") return;

        const workspaceFileSystem = yield* WorkspaceFileSystem;
        const path = yield* Path.Path;
        const cwd = yield* makeTempDir;
        const absolutePath = path.join(cwd, "read-only.txt");
        yield* writeTextFile(cwd, "read-only.txt", "loaded\n");
        const loaded = yield* workspaceFileSystem.readFile({ cwd, relativePath: "read-only.txt" });
        yield* Effect.promise(() => NodeFs.chmod(absolutePath, 0o444));

        const error = yield* workspaceFileSystem
          .writeFile({
            cwd,
            relativePath: loaded.relativePath,
            contents: "manual edit\n",
            expectedVersion: loaded.version!,
            encoding: loaded.encoding!,
            lineEnding: loaded.lineEnding!,
          })
          .pipe(Effect.flip);

        expect(error.message).toContain("workspaceFileSystem.writeFile failed");
        expect(yield* Effect.promise(() => NodeFs.readFile(absolutePath, "utf8"))).toBe("loaded\n");
      }),
    );

    it.effect("invalidates workspace entry search cache after writes", () =>
      Effect.gen(function* () {
        const workspaceEntries = yield* WorkspaceEntries;
        const workspaceFileSystem = yield* WorkspaceFileSystem;
        const cwd = yield* makeTempDir;
        yield* writeTextFile(cwd, "src/existing.ts", "export {};\n");

        const beforeWrite = yield* workspaceEntries.search({ cwd, query: "rpc", limit: 10 });
        expect(beforeWrite).toEqual({ entries: [], truncated: false });

        yield* workspaceFileSystem.writeFile({
          cwd,
          relativePath: "plans/effect-rpc.md",
          contents: "# Plan\n",
        });

        const afterWrite = yield* workspaceEntries.search({ cwd, query: "rpc", limit: 10 });
        expect(afterWrite.entries).toEqual(
          expect.arrayContaining([expect.objectContaining({ path: "plans/effect-rpc.md" })]),
        );
        expect(afterWrite.truncated).toBe(false);
      }),
    );

    it.effect("rejects writes outside the workspace root", () =>
      Effect.gen(function* () {
        const workspaceFileSystem = yield* WorkspaceFileSystem;
        const cwd = yield* makeTempDir;
        const path = yield* Path.Path;
        const fileSystem = yield* FileSystem.FileSystem;

        const error = yield* workspaceFileSystem
          .writeFile({
            cwd,
            relativePath: "../escape.md",
            contents: "# nope\n",
            expectedVersion: `sha256:${"0".repeat(64)}`,
            encoding: "utf8",
            lineEnding: "lf",
          })
          .pipe(Effect.flip);

        expect(error.message).toContain(
          "Workspace file path must be relative to the project root: ../escape.md",
        );
        const escapedPath = path.resolve(cwd, "..", "escape.md");
        const escapedStat = yield* fileSystem
          .stat(escapedPath)
          .pipe(Effect.catch(() => Effect.succeed(null)));
        expect(escapedStat).toBeNull();
      }),
    );

    it.effect("rejects missing files beneath a symlinked parent outside the workspace", () =>
      Effect.gen(function* () {
        const workspaceFileSystem = yield* WorkspaceFileSystem;
        const path = yield* Path.Path;
        const cwd = yield* makeTempDir;
        const outside = yield* makeTempDir;
        yield* Effect.promise(() =>
          makeDirectorySymlink(outside, path.join(cwd, "linked-outside")),
        );

        const error = yield* workspaceFileSystem
          .writeFile({
            cwd,
            relativePath: "linked-outside/new/deep/file.txt",
            contents: "must stay inside\n",
          })
          .pipe(Effect.flip);

        expect(error.message).toContain(
          "Workspace file path must be relative to the project root: linked-outside/new/deep/file.txt",
        );
        const escapedStat = yield* Effect.promise(() =>
          NodeFs.stat(path.join(outside, "new/deep/file.txt")).catch(() => null),
        );
        expect(escapedStat).toBeNull();
      }),
    );

    it.effect("does not replace existing files through an outside symlinked parent", () =>
      Effect.gen(function* () {
        const workspaceFileSystem = yield* WorkspaceFileSystem;
        const path = yield* Path.Path;
        const cwd = yield* makeTempDir;
        const outside = yield* makeTempDir;
        yield* writeTextFile(outside, "existing.txt", "outside original\n");
        yield* Effect.promise(() =>
          makeDirectorySymlink(outside, path.join(cwd, "linked-outside")),
        );

        const error = yield* workspaceFileSystem
          .writeFile({
            cwd,
            relativePath: "linked-outside/existing.txt",
            contents: "replacement\n",
          })
          .pipe(Effect.flip);
        const saved = yield* Effect.promise(() =>
          NodeFs.readFile(path.join(outside, "existing.txt"), "utf8"),
        );

        expect(error.message).toContain(
          "Workspace file path must be relative to the project root: linked-outside/existing.txt",
        );
        expect(saved).toBe("outside original\n");
      }),
    );

    it.effect("writes missing files through symlinked parents that stay inside the workspace", () =>
      Effect.gen(function* () {
        const workspaceFileSystem = yield* WorkspaceFileSystem;
        const path = yield* Path.Path;
        const cwd = yield* makeTempDir;
        yield* Effect.promise(() => NodeFs.mkdir(path.join(cwd, "actual")));
        yield* Effect.promise(() =>
          makeDirectorySymlink(path.join(cwd, "actual"), path.join(cwd, "linked-inside")),
        );

        const result = yield* workspaceFileSystem.writeFile({
          cwd,
          relativePath: "linked-inside/new/deep/file.txt",
          contents: "allowed\n",
        });
        const saved = yield* Effect.promise(() =>
          NodeFs.readFile(path.join(cwd, "actual/new/deep/file.txt"), "utf8"),
        );

        expect(result.relativePath).toBe("linked-inside/new/deep/file.txt");
        expect(result.version).toMatch(/^sha256:[0-9a-f]{64}$/);
        expect(saved).toBe("allowed\n");
      }),
    );

    it.effect("preserves an in-workspace file symlink while replacing its target", () =>
      Effect.gen(function* () {
        const workspaceFileSystem = yield* WorkspaceFileSystem;
        const path = yield* Path.Path;
        const cwd = yield* makeTempDir;
        yield* writeTextFile(cwd, "actual/file.txt", "before\n");
        let relativePath = "alias.txt";
        let linkPath = path.join(cwd, "alias.txt");
        yield* Effect.promise(async () => {
          try {
            await NodeFs.symlink(path.join(cwd, "actual/file.txt"), linkPath);
          } catch (error) {
            if (process.platform !== "win32" || (error as NodeJS.ErrnoException).code !== "EPERM") {
              throw error;
            }
            linkPath = path.join(cwd, "alias");
            await makeDirectorySymlink(path.join(cwd, "actual"), linkPath);
            relativePath = "alias/file.txt";
          }
        });

        yield* workspaceFileSystem.writeFile({
          cwd,
          relativePath,
          contents: "after\n",
        });

        const aliasStat = yield* Effect.promise(() => NodeFs.lstat(linkPath));
        const saved = yield* Effect.promise(() =>
          NodeFs.readFile(path.join(cwd, "actual/file.txt"), "utf8"),
        );
        expect(aliasStat.isSymbolicLink()).toBe(true);
        expect(saved).toBe("after\n");
      }),
    );

    it.effect("atomically replaces an existing regular file", () =>
      Effect.gen(function* () {
        const workspaceFileSystem = yield* WorkspaceFileSystem;
        const path = yield* Path.Path;
        const cwd = yield* makeTempDir;
        yield* writeTextFile(cwd, "existing.txt", "before\n");

        yield* workspaceFileSystem.writeFile({
          cwd,
          relativePath: "existing.txt",
          contents: "after\n",
        });

        const saved = yield* Effect.promise(() =>
          NodeFs.readFile(path.join(cwd, "existing.txt"), "utf8"),
        );
        const savedStat = yield* Effect.promise(() => NodeFs.lstat(path.join(cwd, "existing.txt")));
        expect(saved).toBe("after\n");
        expect(savedStat.isFile()).toBe(true);
      }),
    );

    it.effect("preserves exact permissions when replacement creation is masked by umask", () =>
      Effect.gen(function* () {
        if (process.platform === "win32") return;

        const workspaceFileSystem = yield* WorkspaceFileSystem;
        const path = yield* Path.Path;
        const cwd = yield* makeTempDir;
        const absolutePath = path.join(cwd, "mode-preserved.txt");
        yield* writeTextFile(cwd, "mode-preserved.txt", "before\n");
        yield* Effect.promise(() => NodeFs.chmod(absolutePath, 0o664));

        yield* Effect.acquireUseRelease(
          Effect.sync(() => process.umask(0o077)),
          () =>
            workspaceFileSystem.writeFile({
              cwd,
              relativePath: "mode-preserved.txt",
              contents: "after\n",
            }),
          (previousUmask) =>
            Effect.sync(() => {
              process.umask(previousUmask);
            }),
        );

        const saved = yield* Effect.promise(() => NodeFs.readFile(absolutePath, "utf8"));
        const savedStat = yield* Effect.promise(() => NodeFs.stat(absolutePath));
        expect(saved).toBe("after\n");
        expect(savedStat.mode & 0o777).toBe(0o664);
      }),
    );

    it.effect("rejects dangling symlink write targets", () =>
      Effect.gen(function* () {
        const workspaceFileSystem = yield* WorkspaceFileSystem;
        const path = yield* Path.Path;
        const cwd = yield* makeTempDir;
        const outside = yield* makeTempDir;
        const missingOutsideTarget = path.join(outside, "missing.txt");
        let relativePath = "dangling.txt";
        let linkPath = path.join(cwd, "dangling.txt");
        yield* Effect.promise(async () => {
          try {
            await NodeFs.symlink(missingOutsideTarget, linkPath);
          } catch (error) {
            if (process.platform !== "win32" || (error as NodeJS.ErrnoException).code !== "EPERM") {
              throw error;
            }
            await makeDirectorySymlink(path.join(outside, "missing-dir"), linkPath);
            relativePath = "dangling.txt";
          }
        });

        const error = yield* workspaceFileSystem
          .writeFile({ cwd, relativePath, contents: "must not escape\n" })
          .pipe(Effect.flip);

        expect(error.message).toContain("workspaceFileSystem.writeFile failed");
        const outsideStat = yield* Effect.promise(() =>
          NodeFs.stat(missingOutsideTarget).catch(() => null),
        );
        const danglingStat = yield* Effect.promise(() => NodeFs.lstat(linkPath));
        expect(outsideStat).toBeNull();
        expect(danglingStat.isSymbolicLink()).toBe(true);
      }),
    );
  });

  describe("explorer entries", () => {
    it.effect("creates files and folders without replacing existing entries", () =>
      Effect.gen(function* () {
        const service = yield* WorkspaceFileSystem;
        const cwd = yield* makeTempDir;
        yield* writeTextFile(cwd, "notes.md", "keep");

        expect(
          yield* service.createEntry({ cwd, relativePath: "src/new.ts", kind: "file" }),
        ).toEqual({ relativePath: "src/new.ts" });
        expect(yield* Effect.promise(() => NodeFs.readFile(`${cwd}/src/new.ts`, "utf8"))).toBe("");
        yield* service.createEntry({ cwd, relativePath: "docs/specs", kind: "directory" });
        expect((yield* Effect.promise(() => NodeFs.stat(`${cwd}/docs/specs`))).isDirectory()).toBe(
          true,
        );

        const duplicate = yield* service
          .createEntry({ cwd, relativePath: "notes.md", kind: "file" })
          .pipe(Effect.flip);
        expect(duplicate.message).toContain("notes.md already exists.");
        expect(yield* Effect.promise(() => NodeFs.readFile(`${cwd}/notes.md`, "utf8"))).toBe(
          "keep",
        );
        const escaping = yield* service
          .createEntry({ cwd, relativePath: "../outside", kind: "directory" })
          .pipe(Effect.flip);
        expect(escaping._tag).toBe("WorkspacePathOutsideRootError");
      }),
    );

    it.effect("deletes files and folders but only the link, never its target", () =>
      Effect.gen(function* () {
        const service = yield* WorkspaceFileSystem;
        const cwd = yield* makeTempDir;
        const outside = yield* makeTempDir;
        yield* writeTextFile(cwd, "dir/a.txt", "a");
        yield* writeTextFile(cwd, "b.txt", "b");
        yield* writeTextFile(outside, "secret.txt", "s");
        yield* Effect.promise(() => makeDirectorySymlink(outside, `${cwd}/dir/link`));
        yield* Effect.promise(() => makeDirectorySymlink(outside, `${cwd}/escape`));

        expect(yield* service.deleteEntry({ cwd, relativePath: "b.txt" })).toEqual({
          relativePath: "b.txt",
          kind: "file",
        });
        expect(yield* service.deleteEntry({ cwd, relativePath: "escape" })).toEqual({
          relativePath: "escape",
          kind: "file",
        });
        expect(yield* service.deleteEntry({ cwd, relativePath: "dir" })).toEqual({
          relativePath: "dir",
          kind: "directory",
        });
        expect(yield* Effect.promise(() => NodeFs.readdir(cwd))).toEqual([]);
        expect(yield* Effect.promise(() => NodeFs.readFile(`${outside}/secret.txt`, "utf8"))).toBe(
          "s",
        );

        // A path through a link that leaves the root is refused.
        yield* Effect.promise(() => makeDirectorySymlink(outside, `${cwd}/via`));
        const throughLink = yield* service
          .deleteEntry({ cwd, relativePath: "via/secret.txt" })
          .pipe(Effect.flip);
        expect(throughLink._tag).toBe("WorkspacePathOutsideRootError");
        expect(yield* Effect.promise(() => NodeFs.readFile(`${outside}/secret.txt`, "utf8"))).toBe(
          "s",
        );
        const root = yield* service.deleteEntry({ cwd, relativePath: "." }).pipe(Effect.flip);
        expect(root._tag).toBe("WorkspacePathOutsideRootError");
      }),
    );

    it.effect("moves files and folders into another folder or the root", () =>
      Effect.gen(function* () {
        const service = yield* WorkspaceFileSystem;
        const cwd = yield* makeTempDir;
        yield* writeTextFile(cwd, "notes.md", "n");
        yield* writeTextFile(cwd, "src/lib/a.ts", "a");
        yield* Effect.promise(() => NodeFs.mkdir(`${cwd}/archive`));

        expect(
          yield* service.moveEntry({
            cwd,
            relativePath: "notes.md",
            destinationDirectory: "archive",
          }),
        ).toEqual({ relativePath: "archive/notes.md", kind: "file" });
        expect(
          yield* service.moveEntry({
            cwd,
            relativePath: "src/lib",
            destinationDirectory: "archive/",
          }),
        ).toEqual({ relativePath: "archive/lib", kind: "directory" });
        expect(
          yield* service.moveEntry({
            cwd,
            relativePath: "archive/lib/a.ts",
            destinationDirectory: "",
          }),
        ).toEqual({ relativePath: "a.ts", kind: "file" });
        expect(
          yield* Effect.promise(() => NodeFs.readFile(`${cwd}/archive/notes.md`, "utf8")),
        ).toBe("n");
        expect(yield* Effect.promise(() => NodeFs.readFile(`${cwd}/a.ts`, "utf8"))).toBe("a");
        expect((yield* Effect.promise(() => NodeFs.readdir(`${cwd}/src`))).length).toBe(0);
        // Already in that folder: nothing to do.
        expect(
          yield* service.moveEntry({ cwd, relativePath: "a.ts", destinationDirectory: "" }),
        ).toEqual({ relativePath: "a.ts", kind: "file" });
      }),
    );

    it.effect("never replaces an entry and never moves a folder into itself", () =>
      Effect.gen(function* () {
        const service = yield* WorkspaceFileSystem;
        const cwd = yield* makeTempDir;
        yield* writeTextFile(cwd, "a.txt", "new");
        yield* writeTextFile(cwd, "docs/a.txt", "keep");
        yield* writeTextFile(cwd, "docs/specs/x.md", "x");

        const taken = yield* service
          .moveEntry({ cwd, relativePath: "a.txt", destinationDirectory: "docs" })
          .pipe(Effect.flip);
        expect(taken._tag).toBe("WorkspaceFileSystemError");
        expect(taken._tag === "WorkspaceFileSystemError" && taken.detail).toBe(
          "a.txt already exists in docs.",
        );
        expect(yield* Effect.promise(() => NodeFs.readFile(`${cwd}/docs/a.txt`, "utf8"))).toBe(
          "keep",
        );
        expect(yield* Effect.promise(() => NodeFs.readFile(`${cwd}/a.txt`, "utf8"))).toBe("new");

        const intoItself = yield* service
          .moveEntry({ cwd, relativePath: "docs", destinationDirectory: "docs/specs" })
          .pipe(Effect.flip);
        expect(intoItself._tag === "WorkspaceFileSystemError" && intoItself.detail).toBe(
          "docs cannot be moved into itself.",
        );
        const ontoItself = yield* service
          .moveEntry({ cwd, relativePath: "docs", destinationDirectory: "docs" })
          .pipe(Effect.flip);
        expect(ontoItself._tag).toBe("WorkspaceFileSystemError");
        const intoFile = yield* service
          .moveEntry({ cwd, relativePath: "a.txt", destinationDirectory: "docs/a.txt" })
          .pipe(Effect.flip);
        expect(intoFile._tag === "WorkspaceFileSystemError" && intoFile.detail).toBe(
          "docs/a.txt is not a folder.",
        );
        const missing = yield* service
          .moveEntry({ cwd, relativePath: "gone.txt", destinationDirectory: "docs" })
          .pipe(Effect.flip);
        expect(missing._tag === "WorkspaceFileSystemError" && missing.detail).toBe(
          "gone.txt no longer exists.",
        );
        const root = yield* service
          .moveEntry({ cwd, relativePath: ".", destinationDirectory: "docs" })
          .pipe(Effect.flip);
        expect(root._tag).toBe("WorkspacePathOutsideRootError");
        expect(yield* Effect.promise(() => NodeFs.readFile(`${cwd}/docs/specs/x.md`, "utf8"))).toBe(
          "x",
        );
      }),
    );

    it.effect("moves a link as a link and refuses paths that leave the root", () =>
      Effect.gen(function* () {
        const service = yield* WorkspaceFileSystem;
        const cwd = yield* makeTempDir;
        const outside = yield* makeTempDir;
        yield* writeTextFile(outside, "secret.txt", "s");
        yield* writeTextFile(cwd, "a.txt", "a");
        yield* Effect.promise(() => NodeFs.mkdir(`${cwd}/inside`));
        yield* Effect.promise(() => makeDirectorySymlink(outside, `${cwd}/escape`));

        // The link itself moves; its target stays where it is.
        expect(
          yield* service.moveEntry({ cwd, relativePath: "escape", destinationDirectory: "inside" }),
        ).toEqual({ relativePath: "inside/escape", kind: "file" });
        expect(
          (yield* Effect.promise(() => NodeFs.lstat(`${cwd}/inside/escape`))).isSymbolicLink(),
        ).toBe(true);
        expect(yield* Effect.promise(() => NodeFs.readdir(outside))).toEqual(["secret.txt"]);

        // Neither a destination nor a source reached through that link is accepted.
        const intoOutside = yield* service
          .moveEntry({ cwd, relativePath: "a.txt", destinationDirectory: "inside/escape" })
          .pipe(Effect.flip);
        expect(intoOutside._tag).toBe("WorkspacePathOutsideRootError");
        const fromOutside = yield* service
          .moveEntry({ cwd, relativePath: "inside/escape/secret.txt", destinationDirectory: "" })
          .pipe(Effect.flip);
        expect(fromOutside._tag).toBe("WorkspacePathOutsideRootError");
        const lexical = yield* service
          .moveEntry({ cwd, relativePath: "a.txt", destinationDirectory: "../" })
          .pipe(Effect.flip);
        expect(lexical._tag).toBe("WorkspacePathOutsideRootError");
        expect(yield* Effect.promise(() => NodeFs.readdir(outside))).toEqual(["secret.txt"]);
        expect(yield* Effect.promise(() => NodeFs.readFile(`${cwd}/a.txt`, "utf8"))).toBe("a");
      }),
    );

    it.effect("renames in place without replacing and without following links", () =>
      Effect.gen(function* () {
        const service = yield* WorkspaceFileSystem;
        const cwd = yield* makeTempDir;
        const outside = yield* makeTempDir;
        yield* writeTextFile(cwd, "docs/a.md", "a");
        yield* writeTextFile(cwd, "docs/b.md", "b");
        yield* writeTextFile(outside, "secret.txt", "s");
        yield* Effect.promise(() => makeDirectorySymlink(outside, `${cwd}/link`));

        expect(
          yield* service.renameEntry({ cwd, relativePath: "docs/a.md", newName: "c.md" }),
        ).toEqual({ relativePath: "docs/c.md", kind: "file" });
        expect(yield* service.renameEntry({ cwd, relativePath: "docs", newName: "notes" })).toEqual(
          { relativePath: "notes", kind: "directory" },
        );
        expect(
          yield* service.renameEntry({ cwd, relativePath: "link", newName: "renamed-link" }),
        ).toEqual({ relativePath: "renamed-link", kind: "file" });
        expect(yield* Effect.promise(() => NodeFs.readdir(outside))).toEqual(["secret.txt"]);
        // A case-only rename is not a clash with itself, also on case-insensitive disks.
        expect(
          yield* service.renameEntry({ cwd, relativePath: "notes/c.md", newName: "C.md" }),
        ).toEqual({ relativePath: "notes/C.md", kind: "file" });
        expect(yield* Effect.promise(() => NodeFs.readdir(`${cwd}/notes`))).toEqual(
          expect.arrayContaining(["C.md", "b.md"]),
        );

        const taken = yield* service
          .renameEntry({ cwd, relativePath: "notes/C.md", newName: "b.md" })
          .pipe(Effect.flip);
        expect(taken._tag === "WorkspaceFileSystemError" && taken.detail).toBe(
          "b.md already exists in notes.",
        );
        expect(yield* Effect.promise(() => NodeFs.readFile(`${cwd}/notes/b.md`, "utf8"))).toBe("b");
        for (const newName of ["../escape.md", "a/b.md", ".."]) {
          const invalid = yield* service
            .renameEntry({ cwd, relativePath: "notes/b.md", newName })
            .pipe(Effect.flip);
          expect(invalid._tag === "WorkspaceFileSystemError" && invalid.detail).toBe(
            `${newName} is not a valid name.`,
          );
        }
        const throughLink = yield* service
          .renameEntry({ cwd, relativePath: "renamed-link/secret.txt", newName: "x.txt" })
          .pipe(Effect.flip);
        expect(throughLink._tag).toBe("WorkspacePathOutsideRootError");
        const root = yield* service
          .renameEntry({ cwd, relativePath: ".", newName: "x" })
          .pipe(Effect.flip);
        expect(root._tag).toBe("WorkspacePathOutsideRootError");
        expect(yield* Effect.promise(() => NodeFs.readdir(outside))).toEqual(["secret.txt"]);
      }),
    );
  });
});
