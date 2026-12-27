// FILE: threadHierarchy.ts
// Purpose: Parent/child traversal over subagent thread linkage shared by server and web.
// Exports: collectSubagentDescendants, createSubagentDescendantCollector

interface HierarchyThread {
  readonly id: string;
  readonly parentThreadId?: string | null | undefined;
}

// Indexes `threads` once and returns a lookup for the subtree below any of them.
// Use it instead of `collectSubagentDescendants` when several roots are read from one list.
//
// The lookup collects every thread reachable from `rootThreadId` through `parentThreadId`
// links, breadth-first, excluding the root itself. Subagent threads are only
// reachable through their parent thread, so lifecycle changes on a parent
// (archive, restore, delete) apply to this whole subtree. Visited tracking keeps
// corrupted self- or cyclic linkage from hanging the caller.
export function createSubagentDescendantCollector<T extends HierarchyThread>(
  threads: readonly T[],
): (rootThreadId: T["id"]) => T[] {
  const childrenByParentId = new Map<string, T[]>();
  for (const thread of threads) {
    const parentThreadId = thread.parentThreadId ?? null;
    if (parentThreadId === null) {
      continue;
    }
    const siblings = childrenByParentId.get(parentThreadId);
    if (siblings === undefined) {
      childrenByParentId.set(parentThreadId, [thread]);
    } else {
      siblings.push(thread);
    }
  }

  return (rootThreadId) => {
    const descendants: T[] = [];
    const visitedThreadIds = new Set<string>([rootThreadId]);
    const queue: string[] = [rootThreadId];
    for (let index = 0; index < queue.length; index += 1) {
      const parentThreadId = queue[index];
      if (parentThreadId === undefined) {
        break;
      }
      for (const child of childrenByParentId.get(parentThreadId) ?? []) {
        if (visitedThreadIds.has(child.id)) {
          continue;
        }
        visitedThreadIds.add(child.id);
        descendants.push(child);
        queue.push(child.id);
      }
    }
    return descendants;
  };
}

// The subtree below one thread; see `createSubagentDescendantCollector` for the order.
export function collectSubagentDescendants<T extends HierarchyThread>(
  threads: readonly T[],
  rootThreadId: T["id"],
): T[] {
  return createSubagentDescendantCollector(threads)(rootThreadId);
}
