import type { Thread } from "./types";

function normalizeWorktreePath(path: string | null): string | null {
  const trimmed = path?.trim();
  if (!trimmed) {
    return null;
  }
  return trimmed;
}

export function getOrphanedWorktreePathForThread(
  threads: readonly Thread[],
  threadId: Thread["id"],
): string | null {
  const targetThread = threads.find((thread) => thread.id === threadId);
  if (!targetThread) {
    return null;
  }

  const targetWorktreePath = normalizeWorktreePath(targetThread.worktreePath);
  if (!targetWorktreePath) {
    return null;
  }

  const isShared = threads.some((thread) => {
    if (thread.id === threadId) {
      return false;
    }
    return normalizeWorktreePath(thread.worktreePath) === targetWorktreePath;
  });

  return isShared ? null : targetWorktreePath;
}

export type WorktreeAssociation = {
  worktreePath?: string | null | undefined;
  associatedWorktreePath?: string | null | undefined;
};

function associatedPaths(thread: WorktreeAssociation): Set<string> {
  const paths = new Set<string>();
  for (const candidate of [thread.worktreePath, thread.associatedWorktreePath]) {
    const normalized = candidate?.trim();
    if (normalized) paths.add(normalized);
  }
  return paths;
}

/** Whether a thread records `worktreePath` as its current or associated worktree. */
export function isThreadAssociatedWithWorktree(
  thread: WorktreeAssociation,
  worktreePath: string,
): boolean {
  return associatedPaths(thread).has(worktreePath);
}

/** Threads by the worktrees they record, under the rule of `isThreadAssociatedWithWorktree`. */
export function indexThreadsByWorktree<T extends WorktreeAssociation>(
  threads: readonly T[],
): Map<string, T[]> {
  const threadsByPath = new Map<string, T[]>();
  for (const thread of threads) {
    for (const path of associatedPaths(thread)) {
      const linked = threadsByPath.get(path);
      if (linked) linked.push(thread);
      else threadsByPath.set(path, [thread]);
    }
  }
  return threadsByPath;
}

export function formatWorktreePathForDisplay(worktreePath: string): string {
  const trimmed = worktreePath.trim();
  if (!trimmed) {
    return worktreePath;
  }

  const normalized = trimmed.replace(/\\/g, "/").replace(/\/+$/, "");
  const parts = normalized.split("/");
  const lastPart = parts[parts.length - 1]?.trim() ?? "";
  return lastPart.length > 0 ? lastPart : trimmed;
}
