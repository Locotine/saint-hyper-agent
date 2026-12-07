// FILE: workspaceWatchKey.ts
// Purpose: Canonical stream key and relative-directory normalization for workspace-change watches.
// Layer: Shared server/web protocol policy
// Why: The server deduplicates and evicts per-client streams by stream key in wsStreamAdmission.
//      Web transport and server RPC must derive identical keys so two distinct client
//      subscriptions never collide onto one server lease and trigger eviction/reconnect loops.

import {
  PROJECT_WATCH_WORKSPACE_MAX_DIRECTORIES,
  type ProjectWatchWorkspaceInput,
} from "@saint/contracts";

export function normalizeWorkspaceWatchRelativeDirectory(raw: string): string {
  const normalized = raw
    .trim()
    .replaceAll("\\", "/")
    .replace(/^\/+|\/+$/gu, "");
  return normalized === "." ? "" : normalized;
}

export function normalizeWorkspaceWatchDirectories(
  directories?: Iterable<string>,
): readonly string[] {
  if (!directories) return [];
  const unique = new Set<string>();
  for (const dir of directories) {
    const normalized = normalizeWorkspaceWatchRelativeDirectory(dir);
    if (!normalized) continue;
    unique.add(normalized);
  }
  return [...unique].toSorted().slice(0, PROJECT_WATCH_WORKSPACE_MAX_DIRECTORIES);
}

export function projectWorkspaceChangeStreamKey(
  input: Pick<ProjectWatchWorkspaceInput, "cwd" | "directories" | "watchGit">,
): string {
  const cwd = input.cwd.trim();
  const normalizedDirs = normalizeWorkspaceWatchDirectories(input.directories).join("\0");
  const watchGit = input.watchGit !== false ? "1" : "0";
  return `projects.workspace-change:${cwd.length}:${cwd}:${watchGit}:${normalizedDirs}`;
}
