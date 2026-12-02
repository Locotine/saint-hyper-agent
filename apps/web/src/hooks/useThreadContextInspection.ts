// FILE: useThreadContextInspection.ts
// Purpose: On-demand React Query hook calling `provider.getContextUsage` for an active
//          thread when its Context Monitor surface is open, avoiding any background RPC
//          work while closed or for draft/non-live sessions.
// Layer: Chat hooks

import type { ProviderGetContextUsageResult, ProviderKind, ThreadId } from "@saint/contracts";
import { LOCAL_HOST_ID, type HostId } from "@saint/shared/hostId";
import { useQuery } from "@tanstack/react-query";

import { projectApiFor, withHostKey } from "~/lib/projectReactQuery";

const EMPTY_CONTEXT_USAGE_RESULT: ProviderGetContextUsageResult = {
  supported: false,
  live: false,
  categories: [],
  mcpTools: [],
  deferredBuiltinTools: [],
  systemTools: [],
  systemPromptSections: [],
  memoryFiles: [],
  agents: [],
};

export function isSameContextInspectionScope(
  previousKey: readonly unknown[] | undefined,
  currentKey: readonly unknown[],
): boolean {
  if (!previousKey || previousKey.length !== currentKey.length) return false;
  // Key layout: ["provider", "contextUsage", provider, threadId, usageRevision, ...optionalHostId]
  // Preserve placeholder data only across usageRevision updates for the same host + provider + thread.
  return (
    previousKey[0] === currentKey[0] &&
    previousKey[1] === currentKey[1] &&
    previousKey[2] === currentKey[2] &&
    previousKey[3] === currentKey[3] &&
    (previousKey.length <= 5 || previousKey[5] === currentKey[5])
  );
}

export function useThreadContextInspection(input: {
  readonly threadId: ThreadId | null | undefined;
  readonly hostId?: HostId;
  readonly provider?: ProviderKind | null;
  readonly enabled: boolean;
  readonly isServerThread?: boolean;
  readonly usageRevision?: string | null;
}) {
  const hostId = input.hostId ?? LOCAL_HOST_ID;
  const threadId = input.threadId ?? null;
  const shouldFetch =
    input.enabled &&
    threadId !== null &&
    input.isServerThread !== false &&
    input.provider === "claudeAgent";

  const queryKey = withHostKey(
    [
      "provider",
      "contextUsage",
      input.provider ?? "",
      threadId ?? "",
      input.usageRevision ?? "",
    ] as const,
    hostId,
  );

  const query = useQuery({
    queryKey,
    queryFn: async () => {
      if (!threadId) return EMPTY_CONTEXT_USAGE_RESULT;
      const api = projectApiFor(hostId);
      return api.provider.getContextUsage({ threadId });
    },
    enabled: shouldFetch,
    staleTime: 15_000,
    gcTime: 5 * 60_000,
    retry: false,
    placeholderData: (previousData, previousQuery) =>
      shouldFetch && isSameContextInspectionScope(previousQuery?.queryKey, queryKey)
        ? previousData
        : undefined,
  });

  if (!shouldFetch) {
    return {
      ...query,
      data: undefined,
    };
  }
  return query;
}
