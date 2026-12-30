// FILE: useHubsNeedingAttention.ts
// Purpose: Which hubs have a thread waiting on the user, on the computer the caller renders for.
//          One shared selector: the hub rows and the chat header's Hub toggle read the same result.
// Layer: Hook
// Exports: useHubsNeedingAttention

import type { ProjectAgentSummary, ProjectId } from "@saint/contracts";
import { useMemo } from "react";

import {
  createGroupNeedsAttentionSelector,
  type GroupNeedsAttentionGroup,
} from "../components/chat/project/groupOverview.logic";
import { useStore } from "../store";
import type { Project } from "../types";

export function useHubsNeedingAttention(
  hubs: readonly Pick<Project, "id">[],
  summariesByProjectId: ReadonlyMap<ProjectId, ProjectAgentSummary>,
): ReadonlySet<ProjectId> {
  const selectNeedsAttention = useMemo(() => {
    const groups = new Map<ProjectId, GroupNeedsAttentionGroup>();
    for (const { id } of hubs) {
      const summary = summariesByProjectId.get(id);
      groups.set(id, {
        projectId: id,
        coordinatorThreadId: summary?.coordinatorThreadId ?? null,
        memberThreadIds: new Set(summary?.memberThreadIds ?? []),
        needsYouThreadIds: new Set(summary?.needsYouThreadIds ?? []),
      });
    }
    return createGroupNeedsAttentionSelector({ groups });
  }, [hubs, summariesByProjectId]);
  return useStore(selectNeedsAttention);
}
