// FILE: nestedThreads.ts
// Purpose: Groups subagent threads, and the threads an agent opened with Saint's tools (which
//          may run another provider), under their parent for the sidebar and summarizes a
//          parent's nested sessions ("4 nested sessions · 3 failed"), shared by this computer's
//          rows and a remote host's rows.
// Layer: Sidebar support
// Exports: isAgentOpenedThread, agentThreadParents, groupNestedThreads, summarizeNestedThreads, nestedThreadsSummaryLabel

import { resolveSubagentThreadStatusKind } from "./subagentPresentation";

interface NestableThread {
  readonly id: string;
  readonly parentThreadId?: string | null | undefined;
  readonly archivedAt?: string | null | undefined;
  readonly createdAt?: string | undefined;
}

interface AgentThread extends NestableThread {
  readonly projectId: string;
  readonly creationSource?: string | null | undefined;
  readonly sourceThreadId?: string | null | undefined;
  readonly isPinned?: boolean | undefined;
}

/** A thread of its own that another thread's agent opened, on any provider. */
export function isAgentOpenedThread(
  thread: Pick<AgentThread, "parentThreadId" | "creationSource" | "sourceThreadId">,
): boolean {
  return (
    !thread.parentThreadId &&
    thread.creationSource === "saint_mcp" &&
    Boolean(thread.sourceThreadId)
  );
}

/**
 * The listed thread each agent-opened thread sits under. Only its place in the list follows
 * from this: it stays a full thread, so it lists on its own once its opener is gone from the
 * list, or when it is pinned or works in another project.
 */
export function agentThreadParents<T extends AgentThread>(
  listed: readonly T[],
): ReadonlyMap<T["id"], T["id"]> {
  const byId = new Map(listed.map((thread) => [thread.id, thread] as const));
  const parents = new Map<T["id"], T["id"]>();
  for (const thread of listed) {
    if (!isAgentOpenedThread(thread) || thread.isPinned) continue;
    const parent = byId.get(thread.sourceThreadId!);
    // An opener is always older, which also rules out a loop that would hide both.
    if (
      parent &&
      parent.projectId === thread.projectId &&
      (parent.createdAt ?? "") < (thread.createdAt ?? "")
    ) {
      parents.set(thread.id, parent.id);
    }
  }
  return parents;
}

type StatusThread = NestableThread & Parameters<typeof resolveSubagentThreadStatusKind>[0];

/** Live children by parent id, oldest first, like the "Subagent N" labels count them. */
export function groupNestedThreads<T extends NestableThread>(
  threads: readonly T[],
  agentParents?: ReadonlyMap<string, string>,
): ReadonlyMap<string, readonly T[]> {
  const byParent = new Map<string, T[]>();
  for (const thread of threads) {
    const parentId = thread.parentThreadId || agentParents?.get(thread.id);
    if (!parentId || thread.archivedAt) continue;
    const siblings = byParent.get(parentId);
    if (siblings) siblings.push(thread);
    else byParent.set(parentId, [thread]);
  }
  for (const siblings of byParent.values()) {
    siblings.sort(
      (left, right) =>
        (left.createdAt ?? "").localeCompare(right.createdAt ?? "") ||
        left.id.localeCompare(right.id),
    );
  }
  return byParent;
}

/** Every session under `parentId` (children, their children, ...) and how many of them failed. */
export function summarizeNestedThreads<T extends StatusThread>(
  childrenByParent: ReadonlyMap<string, readonly T[]>,
  parentId: string,
): { readonly count: number; readonly failed: number } {
  const descendants = new Set<T>();
  const collect = (id: string) => {
    for (const child of childrenByParent.get(id) ?? []) {
      if (child.id === parentId || descendants.has(child)) continue;
      descendants.add(child);
      collect(child.id);
    }
  };
  collect(parentId);
  return {
    count: descendants.size,
    failed: [...descendants].filter(
      (thread) => resolveSubagentThreadStatusKind(thread) === "failed",
    ).length,
  };
}

export function nestedThreadsSummaryLabel(summary: {
  readonly count: number;
  readonly failed: number;
}): string {
  const sessions = `${summary.count} nested ${summary.count === 1 ? "session" : "sessions"}`;
  return summary.failed > 0 ? `${sessions} · ${summary.failed} failed` : sessions;
}
