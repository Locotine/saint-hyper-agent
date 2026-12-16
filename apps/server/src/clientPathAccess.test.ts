import fs from "node:fs";
import os from "node:os";
import path from "node:path";

import { Effect, Stream } from "effect";
import { describe, expect, it } from "vitest";

import { WS_METHODS } from "@saint/contracts";

import { CurrentClientScope } from "./clientScope.ts";

import {
  CLIENT_PATH_FIELDS,
  clientMayCreatePreviewGrantAsync,
  clientMayDownloadPathAsync,
  clientMayUsePath,
  clientMayUsePathAsync,
  clientRoots,
  guardClientPaths,
  isOwnedByAnotherClientAsync,
  isPathWithin,
  isPathWithinRoots,
  isRealPathWithin,
  otherClientsRoots,
} from "./clientPathAccess.ts";
import { createLocalPreviewGrant } from "./localImageFiles.ts";

describe("clientPathAccess", () => {
  it("matches the root and its children only", () => {
    expect(isPathWithin("/a/b", "/a/b")).toBe(true);
    expect(isPathWithin("/a/b", "/a/b/c/d.ts")).toBe(true);
    expect(isPathWithin("/a/b", "/a/bc")).toBe(false);
    expect(isPathWithin("/a/b", "/a/b/../x")).toBe(false);
    expect(isPathWithinRoots(["/a/b"], "relative/x")).toBe(false);
  });

  it("rejects live and dangling symlinks pointing outside a client's root", async () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "saint-client-path-"));
    try {
      const mine = path.join(tmp, "mine");
      const theirs = path.join(tmp, "theirs");
      fs.mkdirSync(mine, { recursive: true });
      fs.mkdirSync(theirs, { recursive: true });
      fs.writeFileSync(path.join(theirs, "secret.txt"), "secret");
      const liveEscape = path.join(mine, "escape");
      const danglingEscape = path.join(mine, "dangling");
      fs.symlinkSync(theirs, liveEscape, process.platform === "win32" ? "junction" : "dir");
      if (process.platform === "win32") {
        fs.symlinkSync(path.join(theirs, "future-dir"), danglingEscape, "junction");
      } else {
        fs.symlinkSync(path.join(theirs, "future-file.txt"), danglingEscape);
      }

      expect(await isRealPathWithin(mine, liveEscape)).toBe(false);
      expect(await isRealPathWithin(mine, path.join(liveEscape, "secret.txt"))).toBe(false);
      expect(await isRealPathWithin(mine, danglingEscape)).toBe(false);
      expect(await isRealPathWithin(mine, path.join(mine, "normal.txt"))).toBe(true);

      const readModel = {
        projects: [
          { id: "p1", workspaceRoot: mine, additionalFolders: [], ownerClientId: "alice-00000001" },
        ],
        threads: [],
      } as never;
      expect(
        await clientMayUsePathAsync(readModel, "alice-00000001", path.join(tmp, "wt"), liveEscape),
      ).toBe(false);
      expect(
        await clientMayUsePathAsync(
          readModel,
          "alice-00000001",
          path.join(tmp, "wt"),
          danglingEscape,
        ),
      ).toBe(false);
      expect(
        await clientMayUsePathAsync(
          readModel,
          "alice-00000001",
          path.join(tmp, "wt"),
          path.join(mine, "ok.txt"),
        ),
      ).toBe(true);
    } finally {
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  });

  it("guards shell.openInEditor and terminal.open paths under client scope", () => {
    expect(CLIENT_PATH_FIELDS[WS_METHODS.shellOpenInEditor]).toEqual(["cwd"]);
    expect(CLIENT_PATH_FIELDS[WS_METHODS.terminalOpen]).toEqual(["cwd"]);
  });

  it("collects only the calling client's project folders and worktrees", () => {
    const readModel = {
      projects: [
        {
          id: "p1",
          workspaceRoot: "/mine",
          additionalFolders: ["/mine-extra"],
          ownerClientId: "alice-00000001",
        },
        {
          id: "p2",
          workspaceRoot: "/theirs",
          additionalFolders: [],
          ownerClientId: "bob-00000002",
        },
      ],
      threads: [
        {
          projectId: "p1",
          worktreePath: "/wt/mine",
          workingDirectory: null,
          associatedWorktreePath: null,
        },
        {
          projectId: "p2",
          worktreePath: "/wt/theirs",
          workingDirectory: null,
          associatedWorktreePath: null,
        },
      ],
    } as never;
    expect(clientRoots(readModel, "alice-00000001")).toEqual(["/mine", "/mine-extra", "/wt/mine"]);
  });

  it("ignores soft-deleted projects and threads in both own and other-client root sets", async () => {
    const readModel = {
      projects: [
        {
          id: "p-alice-active",
          workspaceRoot: "/projects/alice/app",
          additionalFolders: [],
          ownerClientId: "alice-00000001",
          deletedAt: null,
        },
        {
          id: "p-alice-deleted",
          workspaceRoot: "/home/shared",
          additionalFolders: [],
          ownerClientId: "alice-00000001",
          deletedAt: "2026-12-01T01:07:11.827Z",
        },
        {
          id: "p-admin-deleted-parent",
          workspaceRoot: "/projects",
          additionalFolders: [],
          ownerClientId: "admin-60d167ed",
          deletedAt: "2026-12-02T09:19:50.177Z",
        },
        {
          id: "p-bob-active",
          workspaceRoot: "/projects/bob/app",
          additionalFolders: [],
          ownerClientId: "bob-00000002",
          deletedAt: null,
        },
      ],
      threads: [
        {
          projectId: "p-alice-active",
          worktreePath: "/wt/alice-deleted",
          workingDirectory: null,
          associatedWorktreePath: null,
          deletedAt: "2026-12-03T00:00:00.000Z",
        },
        {
          projectId: "p-bob-active",
          worktreePath: "/wt/bob-deleted",
          workingDirectory: null,
          associatedWorktreePath: null,
          deletedAt: "2026-12-03T00:00:00.000Z",
        },
      ],
    } as never;

    expect(clientRoots(readModel, "alice-00000001")).toEqual(["/projects/alice/app"]);
    expect(otherClientsRoots(readModel, "alice-00000001")).toEqual(["/projects/bob/app"]);
    expect(
      await isOwnedByAnotherClientAsync(
        readModel,
        "alice-00000001",
        "/projects/alice/app/src/assets/hero.png",
      ),
    ).toBe(false);
    expect(
      await isOwnedByAnotherClientAsync(
        readModel,
        "alice-00000001",
        "/projects/bob/app/secret.png",
      ),
    ).toBe(true);
    expect(
      await clientMayUsePathAsync(readModel, "alice-00000001", "/wt", "/home/shared/other.txt"),
    ).toBe(false);
    expect(
      await clientMayDownloadPathAsync(
        readModel,
        "alice-00000001",
        "/wt",
        "/projects/alice/sibling/notes.md",
      ),
    ).toBe(true);
    expect(
      await clientMayDownloadPathAsync(
        readModel,
        "alice-00000001",
        "/wt",
        "/projects/bob/app/secret.png",
      ),
    ).toBe(false);
    expect(await clientMayDownloadPathAsync(readModel, "alice-00000001", "/wt", "/projects")).toBe(
      false,
    );
  });

  it("allows a fresh worktree nobody claimed, never another client's", () => {
    const readModel = {
      projects: [
        {
          id: "p1",
          workspaceRoot: "/mine",
          additionalFolders: [],
          ownerClientId: "alice-00000001",
        },
        {
          id: "p2",
          workspaceRoot: "/theirs",
          additionalFolders: [],
          ownerClientId: "bob-00000002",
        },
      ],
      threads: [
        {
          projectId: "p2",
          worktreePath: "/wt/repo/theirs",
          workingDirectory: null,
          associatedWorktreePath: null,
        },
      ],
    } as never;
    const may = (path: string) => clientMayUsePath(readModel, "alice-00000001", "/wt", path);
    expect(may("/mine/src")).toBe(true);
    expect(may("/wt/repo/new")).toBe(true);
    expect(may("/wt/repo/theirs/x")).toBe(false);
    expect(may("/wt/repo")).toBe(false);
    expect(may("/wt")).toBe(false);
    expect(may("/theirs")).toBe(false);
    expect(may("/etc")).toBe(false);
    const reserved = new Map([["/wt/repo/new", "bob-00000002"]]);
    expect(clientMayUsePath(readModel, "alice-00000001", "/wt", "/wt/repo/new", reserved)).toBe(
      false,
    );
    expect(clientMayUsePath(readModel, "bob-00000002", "/wt", "/wt/repo/new", reserved)).toBe(true);
  });
});

describe("guardClientPaths", () => {
  const readModel = {
    projects: [
      { id: "p1", workspaceRoot: "/mine", additionalFolders: [], ownerClientId: "alice-00000001" },
    ],
    threads: [],
  } as never;
  const handlers = guardClientPaths(
    {
      [WS_METHODS.projectsReadFile]: (_input: { cwd: string }) => Effect.succeed("read"),
      [WS_METHODS.projectsSubscribeFileChange]: (_input: { cwd: string }) => Stream.make(1, 2),
      [WS_METHODS.projectsListDirectories]: (_input: { cwd: string }) => Effect.succeed("listed"),
    },
    { readModel: Effect.succeed(readModel), worktreesDir: "/wt", denied: () => "denied" },
  );
  const as = <A, E>(scope: string | null, effect: Effect.Effect<A, E, never>) =>
    Effect.runPromise(Effect.result(Effect.provideService(effect, CurrentClientScope, scope)));

  it("lets the owner through and refuses another client, for effects and streams", async () => {
    const read = (cwd: string) => handlers[WS_METHODS.projectsReadFile]({ cwd }) as never;
    expect((await as("alice-00000001", read("/mine/src") as never))._tag).toBe("Success");
    expect((await as("bob-00000002", read("/mine/src") as never))._tag).toBe("Failure");
    expect((await as("alice-00000001", read("/etc") as never))._tag).toBe("Failure");
    const watch = (cwd: string) =>
      Stream.runCollect(handlers[WS_METHODS.projectsSubscribeFileChange]({ cwd }) as never);
    expect((await as("alice-00000001", watch("/mine") as never))._tag).toBe("Success");
    expect((await as("bob-00000002", watch("/mine") as never))._tag).toBe("Failure");
  });

  it("leaves unscoped calls and add-project browsing alone", async () => {
    const read = handlers[WS_METHODS.projectsReadFile]({ cwd: "/anywhere" }) as never;
    expect((await as(null, read))._tag).toBe("Success");
    const list = handlers[WS_METHODS.projectsListDirectories]({ cwd: "/anywhere" }) as never;
    expect((await as("bob-00000002", list))._tag).toBe("Success");
  });

  it("allows preview grants for temp, scratch, and project git-root files while blocking /etc and other clients", async () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "saint-client-preview-"));
    try {
      const repoRoot = path.join(tmp, "repo");
      const subProject = path.join(repoRoot, "apps", "web");
      const bobProject = path.join(tmp, "bob-project");
      const scratchRoot = path.join(tmp, "scratch");
      fs.mkdirSync(path.join(repoRoot, ".git"), { recursive: true });
      fs.mkdirSync(subProject, { recursive: true });
      fs.mkdirSync(bobProject, { recursive: true });
      fs.mkdirSync(scratchRoot, { recursive: true });

      const tmpScreenshot = path.join(tmp, "smoke-r1b-step4.png");
      const scratchVideo = path.join(scratchRoot, "demo.mp4");
      const repoScreenshot = path.join(repoRoot, "root-shot.png");
      const bobSecret = path.join(bobProject, "secret.png");
      fs.writeFileSync(tmpScreenshot, Buffer.from([0x89, 0x50, 0x4e, 0x47]));
      fs.writeFileSync(scratchVideo, Buffer.from("mp4-bytes"));
      fs.writeFileSync(repoScreenshot, Buffer.from([0x89, 0x50, 0x4e, 0x47]));
      fs.writeFileSync(bobSecret, Buffer.from([0x89, 0x50, 0x4e, 0x47]));

      const model = {
        projects: [
          {
            id: "p1",
            workspaceRoot: subProject,
            additionalFolders: [],
            ownerClientId: "alice-00000001",
          },
          {
            id: "p2",
            workspaceRoot: bobProject,
            additionalFolders: [],
            ownerClientId: "bob-00000002",
          },
        ],
        threads: [],
      } as never;

      expect(
        await clientMayCreatePreviewGrantAsync(model, "alice-00000001", "/wt", tmpScreenshot, {
          scratchWorkspacesRoot: scratchRoot,
        }),
      ).toBe(true);
      expect(
        await clientMayCreatePreviewGrantAsync(model, "alice-00000001", "/wt", scratchVideo, {
          scratchWorkspacesRoot: scratchRoot,
        }),
      ).toBe(true);
      expect(
        await clientMayCreatePreviewGrantAsync(model, "alice-00000001", "/wt", repoScreenshot, {
          scratchWorkspacesRoot: scratchRoot,
        }),
      ).toBe(true);
      expect(
        await clientMayCreatePreviewGrantAsync(model, "alice-00000001", "/wt", bobSecret, {
          scratchWorkspacesRoot: scratchRoot,
        }),
      ).toBe(false);
      expect(
        await clientMayCreatePreviewGrantAsync(model, "alice-00000001", "/wt", "/etc/hosts", {
          scratchWorkspacesRoot: scratchRoot,
        }),
      ).toBe(false);

      const previewHandlers = guardClientPaths(
        {
          [WS_METHODS.projectsCreateLocalFilePreviewGrant]: (_input: { path: string }) =>
            Effect.succeed("granted"),
          [WS_METHODS.projectsReadFile]: (_input: {
            cwd: string;
            relativePath: string;
            previewGrant?: string;
          }) => Effect.succeed("read"),
        },
        {
          readModel: Effect.succeed(model),
          worktreesDir: "/wt",
          scratchWorkspacesRoot: scratchRoot,
          denied: () => "denied",
        },
      );

      expect(
        (
          await as(
            "alice-00000001",
            previewHandlers[WS_METHODS.projectsCreateLocalFilePreviewGrant]({
              path: tmpScreenshot,
            }) as never,
          )
        )._tag,
      ).toBe("Success");
      expect(
        (
          await as(
            "alice-00000001",
            previewHandlers[WS_METHODS.projectsCreateLocalFilePreviewGrant]({
              path: bobSecret,
            }) as never,
          )
        )._tag,
      ).toBe("Failure");

      const grant = await createLocalPreviewGrant({ requestedPath: tmpScreenshot });
      expect(
        (
          await as(
            "alice-00000001",
            previewHandlers[WS_METHODS.projectsReadFile]({
              cwd: "/",
              relativePath: tmpScreenshot,
              previewGrant: grant.grant,
            }) as never,
          )
        )._tag,
      ).toBe("Success");
    } finally {
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  });
});
