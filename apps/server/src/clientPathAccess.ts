// Purpose: which folders one desktop client may touch on a server shared by several desktops.
// Layer: server transport support
//
// A client's roots are its own projects' folders and the worktrees of its own threads. Folder
// browsing for "add project" stays open elsewhere; reading, writing and git are held to these roots.
import * as nodeFs from "node:fs/promises";
import nodePath from "node:path";

import { Effect, Stream } from "effect";

import { WS_METHODS, type OrchestrationReadModel } from "@saint/contracts";
import { isSupportedLocalImagePath } from "@saint/shared/localPreviewFiles";
import { SCRATCH_WORKSPACES_DIRNAME } from "@saint/shared/threadWorkspace";

import { resolveCodexGeneratedImageHomes } from "./codexGeneratedImages.ts";
import { CurrentClientScope, type ClientScope } from "./clientScope.ts";
import {
  findGitRoot,
  normalizeLocalPreviewPath,
  resolveAntigravityBrainImageRoots,
  resolveLocalPreviewGrantRealPath,
  temporaryDirectoryRoots,
} from "./localImageFiles.ts";

const caseFold = (value: string) => (process.platform === "win32" ? value.toLowerCase() : value);

const MAX_SYMLINK_DEPTH = 32;

/**
 * Resolves symlinks (including dangling symlinks) through the longest existing ancestor without
 * blocking the server event loop, so containment checks cannot be bypassed by an in-root symlink
 * pointing outside a client's roots while synthetic non-existent paths still normalize cleanly.
 */
async function canonicalizePathAsync(target: string, depth = 0): Promise<string> {
  const resolved = nodePath.resolve(target);
  if (depth >= MAX_SYMLINK_DEPTH) return resolved;
  try {
    return await nodeFs.realpath(resolved);
  } catch {
    // Walk up until we find an existing ancestor (or dangling symlink).
  }
  const suffix: string[] = [];
  let cursor = resolved;
  while (true) {
    try {
      const stat = await nodeFs.lstat(cursor);
      if (stat.isSymbolicLink()) {
        const linkTarget = await nodeFs.readlink(cursor);
        const expanded = nodePath.resolve(nodePath.dirname(cursor), linkTarget);
        const canonicalTarget = await canonicalizePathAsync(expanded, depth + 1);
        return suffix.length > 0 ? nodePath.join(canonicalTarget, ...suffix) : canonicalTarget;
      }
      const realAncestor = await nodeFs.realpath(cursor);
      return suffix.length > 0 ? nodePath.join(realAncestor, ...suffix) : realAncestor;
    } catch {
      const parent = nodePath.dirname(cursor);
      if (parent === cursor) {
        return resolved;
      }
      suffix.unshift(nodePath.basename(cursor));
      cursor = parent;
    }
  }
}

/** Whether `candidate` is `root` or lies below it (separator-aware, so `/a/bc` is not under `/a/b`). */
export function isPathWithin(root: string, candidate: string): boolean {
  const relative = nodePath.relative(
    caseFold(nodePath.resolve(root)),
    caseFold(nodePath.resolve(candidate)),
  );
  return relative === "" || (!relative.startsWith("..") && !nodePath.isAbsolute(relative));
}

/** Symlink-aware containment check (resolves live and dangling symlinks asynchronously). */
export async function isRealPathWithin(root: string, candidate: string): Promise<boolean> {
  const [canonicalRoot, canonicalCandidate] = await Promise.all([
    canonicalizePathAsync(root),
    canonicalizePathAsync(candidate),
  ]);
  return isPathWithin(canonicalRoot, canonicalCandidate);
}

export async function isRealPathWithinRoots(
  roots: Iterable<string>,
  candidate: string,
): Promise<boolean> {
  if (!nodePath.isAbsolute(candidate)) return false;
  const canonicalCandidate = await canonicalizePathAsync(candidate);
  for (const root of roots) {
    const canonicalRoot = await canonicalizePathAsync(root);
    if (isPathWithin(canonicalRoot, canonicalCandidate)) return true;
  }
  return false;
}

export function isPathWithinRoots(roots: Iterable<string>, candidate: string): boolean {
  if (!nodePath.isAbsolute(candidate)) return false;
  for (const root of roots) if (isPathWithin(root, candidate)) return true;
  return false;
}

/** Project folders and thread worktrees owned by `scope` (excluding soft-deleted entries). */
export function clientRoots(
  readModel: Pick<OrchestrationReadModel, "projects" | "threads">,
  scope: Exclude<ClientScope, null>,
): string[] {
  const roots: string[] = [];
  const ownedProjects = new Set<string>();
  for (const project of readModel.projects) {
    if (project.deletedAt != null) continue;
    if ((project.ownerClientId ?? null) !== scope) continue;
    ownedProjects.add(project.id);
    roots.push(project.workspaceRoot, ...(project.additionalFolders ?? []));
  }
  for (const thread of readModel.threads) {
    if (thread.deletedAt != null) continue;
    if (!ownedProjects.has(thread.projectId)) continue;
    for (const path of [
      thread.worktreePath,
      thread.workingDirectory,
      thread.associatedWorktreePath,
    ]) {
      if (path) roots.push(path);
    }
  }
  return roots;
}

/**
 * A worktree the server just created in the shared worktrees folder, before any thread records
 * it: git runs on it first, so it is allowed until some thread claims it.
 * ponytail: another client can use such a path in that short window; record creators if it matters.
 */
function isUnclaimedWorktree(
  readModel: Pick<OrchestrationReadModel, "threads">,
  worktreesDir: string,
  candidate: string,
  scope: string,
  reserved: ReadonlyMap<string, string>,
): boolean {
  if (!isPathWithin(worktreesDir, candidate) || isPathWithin(candidate, worktreesDir)) return false;
  for (const [path, creator] of reserved) {
    if (creator !== scope && (isPathWithin(path, candidate) || isPathWithin(candidate, path))) {
      return false;
    }
  }
  return !readModel.threads.some(
    (thread) =>
      thread.deletedAt == null &&
      [thread.worktreePath, thread.workingDirectory, thread.associatedWorktreePath].some(
        (path) => path && (isPathWithin(path, candidate) || isPathWithin(candidate, path)),
      ),
  );
}

/** Whether `scope` may read, write or run git at `candidate` (symlink-aware async check). */
export async function clientMayUsePathAsync(
  readModel: Pick<OrchestrationReadModel, "projects" | "threads">,
  scope: Exclude<ClientScope, null>,
  worktreesDir: string,
  candidate: string,
  reserved: ReadonlyMap<string, string> = new Map(),
): Promise<boolean> {
  if (!nodePath.isAbsolute(candidate)) return false;
  const canonicalCandidate = await canonicalizePathAsync(candidate);
  const roots = clientRoots(readModel, scope);
  for (const root of roots) {
    const canonicalRoot = await canonicalizePathAsync(root);
    if (isPathWithin(canonicalRoot, canonicalCandidate)) return true;
  }
  const canonicalWorktreesDir = await canonicalizePathAsync(worktreesDir);
  if (
    !isPathWithin(canonicalWorktreesDir, canonicalCandidate) ||
    isPathWithin(canonicalCandidate, canonicalWorktreesDir)
  ) {
    return false;
  }
  for (const [path, creator] of reserved) {
    if (creator === scope) continue;
    const canonicalReserved = await canonicalizePathAsync(path);
    if (
      isPathWithin(canonicalReserved, canonicalCandidate) ||
      isPathWithin(canonicalCandidate, canonicalReserved)
    ) {
      return false;
    }
  }
  for (const thread of readModel.threads) {
    if (thread.deletedAt != null) continue;
    for (const path of [
      thread.worktreePath,
      thread.workingDirectory,
      thread.associatedWorktreePath,
    ]) {
      if (!path) continue;
      const canonicalThreadPath = await canonicalizePathAsync(path);
      if (
        isPathWithin(canonicalThreadPath, canonicalCandidate) ||
        isPathWithin(canonicalCandidate, canonicalThreadPath)
      ) {
        return false;
      }
    }
  }
  return true;
}

/** Active project folders and thread worktrees owned by clients other than `scope`. */
export function otherClientsRoots(
  readModel: Pick<OrchestrationReadModel, "projects" | "threads">,
  scope: Exclude<ClientScope, null>,
): string[] {
  const roots: string[] = [];
  const otherProjects = new Set<string>();
  for (const project of readModel.projects) {
    if (project.deletedAt != null) continue;
    const owner = project.ownerClientId ?? null;
    if (owner === null || owner === scope) continue;
    otherProjects.add(project.id);
    roots.push(project.workspaceRoot, ...(project.additionalFolders ?? []));
  }
  for (const thread of readModel.threads) {
    if (thread.deletedAt != null) continue;
    if (!otherProjects.has(thread.projectId)) continue;
    for (const path of [
      thread.worktreePath,
      thread.workingDirectory,
      thread.associatedWorktreePath,
    ]) {
      if (path) roots.push(path);
    }
  }
  return roots;
}

/** True when `candidate` resolves inside another client's project or worktree. */
export async function isOwnedByAnotherClientAsync(
  readModel: Pick<OrchestrationReadModel, "projects" | "threads">,
  scope: Exclude<ClientScope, null>,
  candidate: string,
  reserved: ReadonlyMap<string, string> = new Map(),
): Promise<boolean> {
  if (!nodePath.isAbsolute(candidate)) return false;
  const canonicalCandidate = await canonicalizePathAsync(candidate);
  for (const root of otherClientsRoots(readModel, scope)) {
    const canonicalRoot = await canonicalizePathAsync(root);
    if (isPathWithin(canonicalRoot, canonicalCandidate)) return true;
  }
  for (const [path, creator] of reserved) {
    if (creator === scope) continue;
    const canonicalReserved = await canonicalizePathAsync(path);
    if (isPathWithin(canonicalReserved, canonicalCandidate)) return true;
  }
  return false;
}

/**
 * Whether `scope` may download a file or directory archive at `candidate`.
 *
 * Allows everything `clientMayUsePathAsync` permits, plus browsed paths outside
 * the client's project roots as long as `candidate` is neither inside nor an
 * ancestor of another client's project or worktree.
 */
export async function clientMayDownloadPathAsync(
  readModel: Pick<OrchestrationReadModel, "projects" | "threads">,
  scope: Exclude<ClientScope, null>,
  worktreesDir: string,
  candidate: string,
  reserved: ReadonlyMap<string, string> = new Map(),
): Promise<boolean> {
  if (!nodePath.isAbsolute(candidate)) return false;
  if (await clientMayUsePathAsync(readModel, scope, worktreesDir, candidate, reserved)) {
    return true;
  }
  const canonicalCandidate = await canonicalizePathAsync(candidate);
  for (const root of otherClientsRoots(readModel, scope)) {
    const canonicalRoot = await canonicalizePathAsync(root);
    if (
      isPathWithin(canonicalRoot, canonicalCandidate) ||
      isPathWithin(canonicalCandidate, canonicalRoot)
    ) {
      return false;
    }
  }
  for (const [path, creator] of reserved) {
    if (creator === scope) continue;
    const canonicalReserved = await canonicalizePathAsync(path);
    if (
      isPathWithin(canonicalReserved, canonicalCandidate) ||
      isPathWithin(canonicalCandidate, canonicalReserved)
    ) {
      return false;
    }
  }
  return true;
}

/**
 * Whether `scope` may create a read-only local preview grant for `candidate`.
 *
 * Allows everything `clientMayUsePathAsync` permits, plus server temp dirs
 * (`/tmp`, `os.tmpdir()`), Saint scratch workspaces, and the enclosing git root
 * of one of this client's own projects — while still refusing `/etc` and any
 * folder owned by another client.
 */
export async function clientMayCreatePreviewGrantAsync(
  readModel: Pick<OrchestrationReadModel, "projects" | "threads">,
  scope: Exclude<ClientScope, null>,
  worktreesDir: string,
  candidate: string,
  options: {
    readonly scratchWorkspacesRoot?: string | undefined;
    readonly reserved?: ReadonlyMap<string, string> | undefined;
  } = {},
): Promise<boolean> {
  const reserved = options.reserved ?? new Map<string, string>();
  const normalizedCandidate = normalizeLocalPreviewPath(candidate);
  if (await clientMayUsePathAsync(readModel, scope, worktreesDir, normalizedCandidate, reserved)) {
    return true;
  }
  if (!nodePath.isAbsolute(normalizedCandidate)) return false;
  if (await isOwnedByAnotherClientAsync(readModel, scope, normalizedCandidate, reserved)) {
    return false;
  }
  const canonicalCandidate = await canonicalizePathAsync(normalizedCandidate);

  const tempRoots = await temporaryDirectoryRoots();
  const previewRoots: string[] = [...tempRoots];
  if (options.scratchWorkspacesRoot) {
    previewRoots.push(options.scratchWorkspacesRoot);
  }
  for (const tempRoot of tempRoots) {
    previewRoots.push(nodePath.join(tempRoot, SCRATCH_WORKSPACES_DIRNAME));
  }
  for (const codexHome of resolveCodexGeneratedImageHomes()) {
    previewRoots.push(nodePath.join(codexHome, "generated_images"));
  }
  if (isSupportedLocalImagePath(canonicalCandidate)) {
    previewRoots.push(...(await resolveAntigravityBrainImageRoots()));
  }
  for (const root of previewRoots) {
    const canonicalRoot = await canonicalizePathAsync(root);
    if (isPathWithin(canonicalRoot, canonicalCandidate)) {
      return true;
    }
  }

  // Monorepo subfolder projects may preview files (e.g. screenshots or docs) at their own git root.
  const ownedGitRoots = new Set<string>();
  for (const project of readModel.projects) {
    if (project.deletedAt != null) continue;
    if ((project.ownerClientId ?? null) !== scope) continue;
    const gitRoot = await findGitRoot(project.workspaceRoot);
    if (gitRoot) ownedGitRoots.add(gitRoot);
  }
  for (const gitRoot of ownedGitRoots) {
    const canonicalGitRoot = await canonicalizePathAsync(gitRoot);
    if (isPathWithin(canonicalGitRoot, canonicalCandidate)) {
      return true;
    }
  }

  return false;
}

/** Whether `scope` may read, write or run git at `candidate`. */
export function clientMayUsePath(
  readModel: Pick<OrchestrationReadModel, "projects" | "threads">,
  scope: Exclude<ClientScope, null>,
  worktreesDir: string,
  candidate: string,
  reserved: ReadonlyMap<string, string> = new Map(),
): boolean {
  return (
    isPathWithinRoots(clientRoots(readModel, scope), candidate) ||
    (nodePath.isAbsolute(candidate) &&
      isUnclaimedWorktree(readModel, worktreesDir, candidate, scope, reserved))
  );
}

const CWD = ["cwd"] as const;
const CREATES_WORKTREE = new Set<string>([
  WS_METHODS.gitCreateWorktree,
  WS_METHODS.gitCreateDetachedWorktree,
]);

/**
 * RPCs held to the client's roots, and the input fields that name a path. Left out on purpose:
 * `projects.listDirectories`, `projects.searchLocalEntries`, `git.init` and
 * `projects.provisionFromGitHub` run on folders that are not a project yet (add-project flow).
 */
export const CLIENT_PATH_FIELDS: Readonly<Record<string, readonly string[]>> = {
  ...Object.fromEntries(
    [
      WS_METHODS.projectsSearchEntries,
      WS_METHODS.projectsSearchContent,
      WS_METHODS.projectsPrewarmSearchIndex,
      WS_METHODS.projectsDiscoverScripts,
      WS_METHODS.projectsReadFile,
      WS_METHODS.projectsSubscribeFileChange,
      WS_METHODS.projectsSubscribeWorkspaceChange,
      WS_METHODS.projectsResolveWorkspaceFileReferences,
      WS_METHODS.projectsResolveOutOfRootFileReference,
      WS_METHODS.projectsWriteFile,
      WS_METHODS.projectsCreateEntry,
      WS_METHODS.projectsDeleteEntry,
      WS_METHODS.projectsMoveEntry,
      WS_METHODS.projectsRenameEntry,
      WS_METHODS.projectsRunDevServer,
      WS_METHODS.shellOpenInEditor,
      WS_METHODS.terminalOpen,
      WS_METHODS.editorDebugStart,
      WS_METHODS.editorIntelligence,
      WS_METHODS.gitPull,
      WS_METHODS.gitGithubRepository,
      WS_METHODS.gitStatus,
      WS_METHODS.gitReadWorkingTreeDiff,
      WS_METHODS.gitBlameLine,
      WS_METHODS.gitReadFileAtRev,
      WS_METHODS.gitWorkingTreeDiffStats,
      WS_METHODS.gitSummarizeDiff,
      WS_METHODS.gitRunStackedAction,
      WS_METHODS.gitListBranches,
      WS_METHODS.gitListRecentCommits,
      WS_METHODS.gitCreateBranch,
      WS_METHODS.gitCheckout,
      WS_METHODS.gitStashAndCheckout,
      WS_METHODS.gitStashDrop,
      WS_METHODS.gitStashInfo,
      WS_METHODS.gitRemoveIndexLock,
      WS_METHODS.gitStageFiles,
      WS_METHODS.gitUnstageFiles,
      WS_METHODS.gitResolvePullRequest,
      WS_METHODS.gitPullRequestSnapshot,
      WS_METHODS.gitPreparePullRequestThread,
    ].map((method) => [method, CWD]),
  ),
  [WS_METHODS.projectsCreateLocalFilePreviewGrant]: ["path"],
  [WS_METHODS.projectsCreateHtmlPreviewGrant]: ["path"],
  [WS_METHODS.gitCreateWorktree]: ["cwd", "path"],
  [WS_METHODS.gitCreateDetachedWorktree]: ["cwd", "path", "copyChangesFrom"],
  [WS_METHODS.gitRemoveWorktree]: ["cwd", "path"],
  [WS_METHODS.gitHandoffThread]: ["cwd", "worktreePath"],
};

/**
 * Wraps the handlers of CLIENT_PATH_FIELDS so each first checks that the folders its input names
 * belong to the calling client. Handlers return an Effect or a Stream; an unscoped call (null
 * scope) passes straight through.
 */
export function guardClientPaths<H extends object, E>(
  handlers: H,
  deps: {
    readonly readModel: Effect.Effect<Pick<OrchestrationReadModel, "projects" | "threads">>;
    readonly worktreesDir: string;
    readonly scratchWorkspacesRoot?: string | undefined;
    readonly denied: () => E;
  },
): H {
  // Worktrees this server created, by creating client, until a thread claims them.
  // ponytail: entries live until restart (one short string per worktree created).
  const reserved = new Map<string, string>();
  const reserve = (value: unknown, scope: string | null) => {
    const path = (value as { worktree?: { path?: unknown } } | null)?.worktree?.path;
    if (scope !== null && typeof path === "string") reserved.set(path, scope);
  };
  const check = (method: string, input: Record<string, unknown>) =>
    Effect.gen(function* () {
      const scope = yield* CurrentClientScope;
      if (scope === null) return;
      const readModel = yield* deps.readModel;
      if (
        method === WS_METHODS.projectsReadFile &&
        typeof input.previewGrant === "string" &&
        input.previewGrant.length > 0 &&
        typeof input.relativePath === "string" &&
        nodePath.isAbsolute(input.relativePath)
      ) {
        const grantedRealPath = resolveLocalPreviewGrantRealPath({ token: input.previewGrant });
        if (grantedRealPath !== null) {
          const requestedCanonical = yield* Effect.promise(() =>
            canonicalizePathAsync(input.relativePath as string),
          );
          if (
            requestedCanonical === grantedRealPath &&
            (yield* Effect.promise(() =>
              clientMayCreatePreviewGrantAsync(
                readModel,
                scope,
                deps.worktreesDir,
                grantedRealPath,
                {
                  scratchWorkspacesRoot: deps.scratchWorkspacesRoot,
                  reserved,
                },
              ),
            ))
          ) {
            return;
          }
        }
      }
      for (const field of CLIENT_PATH_FIELDS[method] ?? []) {
        const value = input[field];
        if (typeof value !== "string" || value.length === 0) continue;
        const allowed = yield* Effect.promise(() =>
          method === WS_METHODS.projectsCreateLocalFilePreviewGrant
            ? clientMayCreatePreviewGrantAsync(readModel, scope, deps.worktreesDir, value, {
                scratchWorkspacesRoot: deps.scratchWorkspacesRoot,
                reserved,
              })
            : clientMayUsePathAsync(readModel, scope, deps.worktreesDir, value, reserved),
        );
        if (!allowed) {
          return yield* Effect.fail(deps.denied());
        }
      }
    });
  const guarded = { ...handlers } as Record<string, unknown>;
  for (const method of Object.keys(CLIENT_PATH_FIELDS)) {
    const handler = guarded[method] as
      | ((input: Record<string, unknown>, options: unknown) => unknown)
      | undefined;
    if (handler === undefined) continue;
    guarded[method] = (input: Record<string, unknown>, options: unknown) => {
      const allowed = check(method, input);
      const result = handler(input, options);
      if (!CREATES_WORKTREE.has(method)) {
        return Stream.isStream(result)
          ? Stream.unwrap(Effect.as(allowed, result))
          : Effect.andThen(allowed, result as Effect.Effect<unknown, unknown, unknown>);
      }
      const remember = <A>(created: unknown, value: A) =>
        Effect.map(CurrentClientScope.asEffect(), (scope) => {
          reserve(created, scope);
          return value;
        });
      return Stream.isStream(result)
        ? Stream.unwrap(
            Effect.as(
              allowed,
              Stream.mapEffect(
                result as Stream.Stream<{ kind?: string; result?: unknown }>,
                (event) =>
                  event.kind === "completed"
                    ? remember(event.result, event)
                    : Effect.succeed(event),
              ),
            ),
          )
        : Effect.andThen(
            allowed,
            Effect.flatMap(result as Effect.Effect<unknown>, (value) => remember(value, value)),
          );
    };
  }
  return guarded as H;
}
