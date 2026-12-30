// FILE: useHostThreadActions.ts
// Purpose: Starts a chat or terminal thread in a connected host's project (or adds a project on the host first)
//          and opens it in this window, toasting when the host refuses.
// Layer: Hook
// Exports: useHostThreadActions

import type { ModelSelection, ProjectId } from "@saint/contracts";
import { scopeThread, type HostId } from "@saint/shared/hostId";
import { useNavigate } from "@tanstack/react-router";
import { useCallback } from "react";

import { toastManager } from "~/components/ui/toast";
import { addHostProject, createHostThread, defaultHostEnvMode } from "~/hosts/hostThreadCreate";
import { useTerminalStateStore } from "~/terminalStateStore";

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
      },
    ) => {
      try {
        const threadId = await createHostThread(hostId, projectId, {
          ...options,
          envMode: defaultHostEnvMode(hostId, projectId, options?.entryPoint),
        });
        const scoped = scopeThread(hostId, threadId);
        if (options?.entryPoint === "terminal") {
          // Same terminal-first page a local "New terminal thread" opens; the terminal runs on the host.
          useTerminalStateStore.getState().openTerminalThreadPage(scoped, { terminalOnly: true });
        }
        await navigate({ to: "/$threadId", params: { threadId: scoped } });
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
    async (hostId: HostId, host: string) => {
      try {
        const projectId = await addHostProject(hostId, host);
        if (projectId) await startThread(hostId, host, projectId);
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
