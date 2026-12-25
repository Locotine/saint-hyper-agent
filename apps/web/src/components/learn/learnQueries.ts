// FILE: learnQueries.ts
// Purpose: Reads the learning folder, and opens it as a project a lesson can run in.
// Layer: Web learn data
// Exports: learningStatusQueryOptions, openLearningProject, useStartLesson

import type { ModelSelection, ProjectId } from "@saint/contracts";
import { LOCAL_HOST_ID } from "@saint/shared/hostId";
import { queryOptions, useMutation, useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";

import { toastManager } from "~/components/ui/toast";
import { hostHandle } from "~/hosts/hostScope";
import {
  addHostProjectAtPath,
  createHostThread,
  updateHostThreadMeta,
} from "~/hosts/hostThreadCreate";
import { newCommandId, newMessageId } from "~/lib/utils";
import { ensureLocalNativeApi } from "~/nativeApi";
import { DEFAULT_INTERACTION_MODE, DEFAULT_RUNTIME_MODE } from "~/types";
import { learningProjectOf } from "./learn.logic";

const PROJECT_SYNC_TIMEOUT_MS = 10_000;

const learningStatusQueryKey = ["learning", "status"] as const;

export const learningStatusQueryOptions = () =>
  queryOptions({
    queryKey: learningStatusQueryKey,
    queryFn: () => ensureLocalNativeApi().learning.status({}),
    // The tutor writes the progress files while the learner is in a chat.
    staleTime: 0,
    refetchOnWindowFocus: true,
  });

/** A project just added reaches the store through the server's stream, a moment later. */
function waitForProjectInStore(projectId: ProjectId): Promise<void> {
  const { store } = hostHandle(LOCAL_HOST_ID);
  const isThere = () => store.getState().projects.some((project) => project.id === projectId);
  if (isThere()) return Promise.resolve();
  return new Promise((resolve, reject) => {
    const unsubscribe = store.subscribe(() => {
      if (!isThere()) return;
      clearTimeout(timer);
      unsubscribe();
      resolve();
    });
    const timer = setTimeout(() => {
      unsubscribe();
      reject(
        new Error("The learning folder has not synced into Saint yet. Try again in a moment."),
      );
    }, PROJECT_SYNC_TIMEOUT_MS);
  });
}

/** Makes the learning folder when it is missing and gives the project lessons run in. */
export async function openLearningProject(): Promise<ProjectId> {
  const { folder } = await ensureLocalNativeApi().learning.prepare({});
  const existing = learningProjectOf(hostHandle(LOCAL_HOST_ID).store.getState().projects, folder);
  if (existing) return existing.id;
  const projectId = await addHostProjectAtPath(LOCAL_HOST_ID, folder);
  await waitForProjectInStore(projectId);
  return projectId;
}

export interface LessonStart {
  readonly title: string;
  readonly prompt: string;
  readonly modelSelection: ModelSelection;
}

/** Starts a chat with the tutor on this computer and opens it. */
export function useStartLesson() {
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: async (lesson: LessonStart) => {
      const projectId = await openLearningProject();
      const threadId = await createHostThread(LOCAL_HOST_ID, projectId, {
        modelSelection: lesson.modelSelection,
      });
      if (lesson.title) {
        await updateHostThreadMeta(LOCAL_HOST_ID, threadId, { title: lesson.title });
      }
      await ensureLocalNativeApi().orchestration.dispatchCommand({
        type: "thread.turn.start",
        commandId: newCommandId(),
        threadId,
        message: {
          messageId: newMessageId(),
          role: "user",
          text: lesson.prompt,
          attachments: [],
        },
        runtimeMode: DEFAULT_RUNTIME_MODE,
        interactionMode: DEFAULT_INTERACTION_MODE,
        createdAt: new Date().toISOString(),
      });
      await navigate({ to: "/$threadId", params: { threadId } });
    },
    onSettled: () => queryClient.invalidateQueries({ queryKey: learningStatusQueryKey }),
    onError: (error) =>
      toastManager.add({
        type: "error",
        title: "Couldn't start the lesson",
        description: error instanceof Error ? error.message : "Try again.",
      }),
  });
}
