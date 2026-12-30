// FILE: useHostThreadActions.ts
// Purpose: Starts a chat or terminal thread in a connected host's project (or adds a project on the host first)
//          and opens it in this window, toasting when the host refuses. A new chat that moves to
//          another project takes its unsent message along.
// Layer: Hook
// Exports: useHostThreadActions

import type { ModelSelection, ProjectId, ThreadId } from "@saint/contracts";
import { LOCAL_HOST_ID, scopeLocalThread, scopeThread, type HostId } from "@saint/shared/hostId";
import { useNavigate } from "@tanstack/react-router";
import { useCallback } from "react";

import { toastManager } from "~/components/ui/toast";
import { useComposerDraftStore } from "~/composerDraftStore";
import { hostHandle } from "~/hosts/hostScope";
import {
  addHostProject,
  createHostThread,
  defaultHostEnvMode,
  deleteHostThread,
} from "~/hosts/hostThreadCreate";
import { newThreadId } from "~/lib/utils";
import { useTerminalStateStore } from "~/terminalStateStore";
import { getThreadFromState } from "~/threadDerivation";

/** The new chat the user is looking at while choosing a project somewhere else. */
export interface ReplacedThread {
  readonly hostId: HostId;
  readonly threadId: ThreadId;
}

/** A new chat here is a composer draft until its first message; on a host it exists at once. */
async function createThreadIn(
  hostId: HostId,
  projectId: ProjectId,
  options: Parameters<typeof createHostThread>[2],
): Promise<ThreadId> {
  if (hostId !== LOCAL_HOST_ID) return createHostThread(hostId, projectId, options);
  const threadId = newThreadId();
  const drafts = useComposerDraftStore.getState();
  drafts.registerDraftThread(scopeLocalThread(threadId), {
    projectId,
    ...(options?.envMode ? { envMode: options.envMode } : {}),
  });
  drafts.applyStickyState(scopeLocalThread(threadId));
  return threadId;
}

/** An unstarted host chat the user moved away from would stay in its list as an empty row. */
function isLeftoverHostThread({ hostId, threadId }: ReplacedThread): boolean {
  if (hostId === LOCAL_HOST_ID) return false;
  const thread = getThreadFromState(hostHandle(hostId).store.getState(), threadId);
  return (
    thread !== undefined &&
    thread.session === null &&
    thread.latestTurn === null &&
    thread.messages.length === 0 &&
    !thread.worktreePath
  );
}

export function useHostThreadActions() {
  const navigate = useNavigate();

  const startThread = useCallback(
    async (
      hostId: HostId,
      host: string,
      projectId: ProjectId,
      options?: {
        readonly entryPoint?: "chat" | "terminal" | undefined;
        readonly modelSelection?: ModelSelection | undefined;
        readonly replaces?: ReplacedThread | undefined;
      },
    ) => {
      try {
        const threadId = await createThreadIn(hostId, projectId, {
          entryPoint: options?.entryPoint,
          modelSelection: options?.modelSelection,
          envMode: defaultHostEnvMode(hostId, projectId, options?.entryPoint),
        });
        const scoped = scopeThread(hostId, threadId);
        const replaced = options?.replaces;
        if (replaced) {
          useComposerDraftStore
            .getState()
            .copyTransferableComposerState(scopeThread(replaced.hostId, replaced.threadId), scoped);
        }
        if (options?.entryPoint === "terminal") {
          // Same terminal-first page a local "New terminal thread" opens; the terminal runs on the host.
          useTerminalStateStore.getState().openTerminalThreadPage(scoped, { terminalOnly: true });
        }
        await navigate({ to: "/$threadId", params: { threadId: scoped } });
        if (replaced && isLeftoverHostThread(replaced)) {
          // The new chat is open either way; at worst the empty one stays listed.
          await deleteHostThread(replaced.hostId, replaced.threadId).catch(() => undefined);
        }
      } catch (error) {
        toastManager.add({
          type: "error",
          title: `Could not start a thread on ${host}`,
          description: error instanceof Error ? error.message : String(error),
        });
      }
    },
    [navigate],
  );

  /** Picks a folder on the host, adds it as a project there, then starts a thread in it. */
  const startThreadInNewProject = useCallback(
    async (hostId: HostId, host: string, replaces?: ReplacedThread) => {
      try {
        const projectId = await addHostProject(hostId, host);
        if (projectId) await startThread(hostId, host, projectId, { replaces });
      } catch (error) {
        toastManager.add({
          type: "error",
          title: `Could not add the project on ${host}`,
          description: error instanceof Error ? error.message : String(error),
        });
      }
    },
    [startThread],
  );

  return { startThread, startThreadInNewProject };
}
