import type { ProjectFileChangeEvent, ProjectReadFileResult } from "@saint/contracts";
import { useHostId } from "~/hosts/hostScope";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useCallback, useEffect, useMemo, useRef, useSyncExternalStore } from "react";

import { isRpcCapacityExceededError } from "~/lib/expensiveReadRetry";
import { projectReadFileQueryOptions, refetchFreshProjectFileQuery } from "~/lib/projectReactQuery";
import { refreshGitAfterFileWrite } from "~/lib/gitReactQuery";
import { useProjectFileChangeSubscription } from "./useProjectFileChangeSubscription";
import {
  discardDeletedWorkspaceFileState,
  getWorkspaceEditorSession,
} from "~/lib/workspaceEditorSession";
import {
  INITIAL_WORKSPACE_FILE_EDITOR_STATE,
  isWorkspaceFileEditorDirty,
  isWorkspaceFileNotFoundError,
  resolveWorkspaceFileEditorReadOnlyReason,
} from "~/lib/workspaceFileEditor";

export interface UseWorkspaceFileEditorInput {
  cwd: string | null;
  filePath: string | null;
  enabled: boolean;
  onFileDeleted?: (() => void) | undefined;
}

const subscribeEmpty = () => () => undefined;
const readEmpty = () => INITIAL_WORKSPACE_FILE_EDITOR_STATE;

/** The preview already owns its file query (including path relocation). Both
 * entry points attach to the same canonical buffer and serialized writer. */
export function useWorkspaceFileEditorBuffer(
  input: UseWorkspaceFileEditorInput & {
    file: ProjectReadFileResult | undefined;
  },
) {
  const { cwd, enabled, file, filePath } = input;
  const client = useQueryClient();
  const hostId = useHostId();
  const relativePath = file?.relativePath ?? filePath;
  const session = useMemo(
    () =>
      enabled && cwd !== null && relativePath !== null
        ? getWorkspaceEditorSession(client, cwd, relativePath, hostId)
        : null,
    [client, cwd, enabled, hostId, relativePath],
  );
  const state = useSyncExternalStore(
    session?.subscribe ?? subscribeEmpty,
    session?.getSnapshot ?? readEmpty,
    readEmpty,
  );
  useEffect(() => {
    if (file) session?.load(file);
  }, [file, session]);
  const readOnlyReason = file === undefined ? null : resolveWorkspaceFileEditorReadOnlyReason(file);
  const flush = useCallback(() => session?.flush() ?? Promise.resolve(true), [session]);
  const reloadFromDisk = useCallback(() => {
    void session?.reload();
  }, [session]);
  const handleChange = useCallback((value: string) => session?.change(value), [session]);
  const save = useCallback(() => session?.save(), [session]);
  const overwrite = useCallback(() => session?.overwrite(), [session]);
  const pauseAutosave = useCallback(() => session?.pause(), [session]);
  const resumeAutosave = useCallback(() => session?.resume(), [session]);
  return {
    relativePath,
    state,
    dirty: isWorkspaceFileEditorDirty(state),
    readOnlyReason,
    canEdit:
      session !== null && state.key !== null && file !== undefined && readOnlyReason === null,
    handleChange,
    save,
    overwrite,
    reloadFromDisk,
    flush,
    pauseAutosave,
    resumeAutosave,
  };
}

export function useWorkspaceFileEditor(input: UseWorkspaceFileEditorInput) {
  const client = useQueryClient();
  const hostId = useHostId();
  const fileQuery = useQuery(
    projectReadFileQueryOptions({
      hostId,
      cwd: input.cwd,
      relativePath: input.filePath,
      enabled: input.enabled,
    }),
  );
  const controller = useWorkspaceFileEditorBuffer({ ...input, file: fileQuery.data });
  const reportedDeletedRefreshRef = useRef<string | null>(null);
  const { onFileDeleted } = input;
  const resolvedRelativePath = fileQuery.data?.relativePath ?? null;
  const onFileChange = useCallback(
    (event: ProjectFileChangeEvent) => {
      if (!input.cwd) return;
      void refreshGitAfterFileWrite(client, input.cwd, hostId).catch(() => undefined);
      if (event.type === "deleted" && !controller.dirty && onFileDeleted) {
        discardDeletedWorkspaceFileState(
          client,
          input.cwd,
          [
            ...(resolvedRelativePath ? [resolvedRelativePath] : []),
            ...(input.filePath ? [input.filePath] : []),
          ],
          hostId,
        );
        onFileDeleted();
        return;
      }
      void refetchFreshProjectFileQuery(client, {
        cwd: input.cwd,
        relativePath: input.filePath,
        hostId,
      });
    },
    [
      client,
      controller.dirty,
      hostId,
      input.cwd,
      input.filePath,
      onFileDeleted,
      resolvedRelativePath,
    ],
  );
  useProjectFileChangeSubscription({
    hostId,
    cwd: input.cwd,
    relativePath: resolvedRelativePath,
    enabled: input.enabled,
    onChange: onFileChange,
  });
  const deletedOnRefresh =
    fileQuery.data !== undefined &&
    !controller.dirty &&
    !fileQuery.isFetching &&
    isWorkspaceFileNotFoundError(fileQuery.error) &&
    onFileDeleted !== undefined;
  const deletedRefreshKey = deletedOnRefresh
    ? `${input.cwd ?? ""}\0${input.filePath ?? ""}\0${fileQuery.errorUpdatedAt}`
    : null;
  useEffect(() => {
    if (!deletedOnRefresh || deletedRefreshKey === null || !onFileDeleted) {
      return;
    }
    if (reportedDeletedRefreshRef.current === deletedRefreshKey) {
      return;
    }
    reportedDeletedRefreshRef.current = deletedRefreshKey;
    if (input.cwd) {
      discardDeletedWorkspaceFileState(
        client,
        input.cwd,
        [
          ...(resolvedRelativePath ? [resolvedRelativePath] : []),
          ...(input.filePath ? [input.filePath] : []),
        ],
        hostId,
      );
    }
    onFileDeleted();
  }, [
    client,
    deletedOnRefresh,
    deletedRefreshKey,
    hostId,
    input.cwd,
    input.filePath,
    onFileDeleted,
    resolvedRelativePath,
  ]);
  // A capacity rejection on a re-read is transient: the query keeps its data
  // and refetches on its own interval, so the buffer stays editable.
  const transient = fileQuery.data !== undefined && isRpcCapacityExceededError(fileQuery.error);
  return {
    ...controller,
    loading: fileQuery.isLoading,
    loadError:
      transient || deletedOnRefresh
        ? null
        : fileQuery.error instanceof Error
          ? fileQuery.error.message
          : fileQuery.error
            ? "Could not read file."
            : null,
  };
}

export type WorkspaceFileEditorController = ReturnType<typeof useWorkspaceFileEditor>;
