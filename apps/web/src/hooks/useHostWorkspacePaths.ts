// FILE: useHostWorkspacePaths.ts
// Purpose: The server's own folders (home, chats, studio, hubs) for the computer the caller renders
//          for. This computer's folders say nothing about a host's: with no folders known, a
//          project is classified by the kind its host gave it.
// Layer: Hook
// Exports: useHostWorkspacePaths

import { LOCAL_HOST_ID } from "@saint/shared/hostId";
import { useShallow } from "zustand/react/shallow";

import { useHostId } from "../hosts/hostScope";
import type { ServerWorkspacePaths } from "../lib/serverWorkspacePaths";
import { useWorkspacePathsStore } from "../workspacePathsStore";

const HOST_WORKSPACE_PATHS = {
  homeDir: null,
  chatWorkspaceRoot: null,
  studioWorkspaceRoot: null,
  groupsWorkspaceRoot: null,
} satisfies ServerWorkspacePaths;

export function useHostWorkspacePaths() {
  const hostId = useHostId();
  const local = useWorkspacePathsStore(
    useShallow((state) => ({
      homeDir: state.homeDir,
      chatWorkspaceRoot: state.chatWorkspaceRoot,
      studioWorkspaceRoot: state.studioWorkspaceRoot,
      groupsWorkspaceRoot: state.groupsWorkspaceRoot,
    })),
  );
  return hostId === LOCAL_HOST_ID ? local : HOST_WORKSPACE_PATHS;
}
