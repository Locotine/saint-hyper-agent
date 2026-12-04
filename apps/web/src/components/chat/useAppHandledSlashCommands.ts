// FILE: useAppHandledSlashCommands.ts
// Purpose: Answer Antigravity's /usage, /quota, /credits, /context, /mcp, /model, /config and
//          /help in the app instead of sending them to the model. The result is stored as a
//          `saint.slash-command.result` thread activity (the same client-dispatchable,
//          persisted `thread.activity.append` the automation card uses), so the card is part
//          of the transcript and survives reload. No contract or migration change.
// Layer: Chat hooks
// Depends on: the live provider-usage snapshot (the app-rail rings' source), Saint's
//             `stats.getProviderContributions` and `provider.getMcpStatus` RPCs.

import {
  EventId,
  type ProviderInstanceId,
  type ProviderKind,
  type ServerProviderUsageSnapshot,
} from "@saint/contracts";
import { useQueryClient } from "@tanstack/react-query";
import { useCallback } from "react";

import { apiFor, useHostId } from "~/hosts/hostScope";
import {
  APP_SLASH_COMMAND_RESULT_ACTIVITY_KIND,
  parseAppHandledSlashCommand,
} from "~/lib/appSlashCommandResult";
import type { ContextWindowSnapshot } from "~/lib/contextWindow";
import { serverAllProviderUsageQueryOptions } from "~/lib/serverReactQuery";
import { newCommandId, randomUUID } from "~/lib/utils";
import type { Thread } from "~/types";

import { toastManager } from "../ui/toast";
import {
  buildAppSlashCommandResult,
  commandNeedsUsage,
  providerHandlesSlashCommandsInApp,
} from "./appSlashCommands.logic";

export function useAppHandledSlashCommands(input: {
  readonly activeThread: Thread | undefined;
  readonly isServerThread: boolean;
  readonly provider: ProviderKind | null;
  readonly providerInstanceId: ProviderInstanceId | undefined;
  readonly contextWindow: ContextWindowSnapshot | null;
  readonly modelLabel: string | null;
  readonly clearComposerSlashDraft: () => void;
}) {
  const hostId = useHostId();
  const queryClient = useQueryClient();
  const {
    activeThread,
    isServerThread,
    provider,
    providerInstanceId,
    contextWindow,
    modelLabel,
    clearComposerSlashDraft,
  } = input;

  return useCallback(
    async (trimmedPrompt: string): Promise<boolean> => {
      if (!providerHandlesSlashCommandsInApp(provider) || provider === null) return false;
      const parsed = parseAppHandledSlashCommand(trimmedPrompt);
      if (!parsed) return false;
      if (!activeThread || !isServerThread) {
        toastManager.add({
          type: "info",
          title: `Start the chat first`,
          description: `Send a first message, then run /${parsed.command}. Saint answers it in the app.`,
        });
        return true;
      }
      const api = apiFor(hostId);
      if (!api) return false;
      clearComposerSlashDraft();
      const settled = <T>(promise: Promise<T>): Promise<T | null> =>
        promise.then(
          (value) => value,
          () => null,
        );
      const [usageSnapshots, contributions, mcpStatus] = await Promise.all([
        commandNeedsUsage(parsed.command)
          ? settled(queryClient.fetchQuery(serverAllProviderUsageQueryOptions({ hostId })))
          : Promise.resolve(null),
        commandNeedsUsage(parsed.command)
          ? settled(
              api.stats.getProviderContributions({
                provider,
                ...(providerInstanceId ? { instanceId: providerInstanceId } : {}),
                utcOffsetMinutes: -new Date().getTimezoneOffset(),
              }),
            )
          : Promise.resolve(null),
        parsed.command === "mcp"
          ? settled(api.provider.getMcpStatus({ threadId: activeThread.id }))
          : Promise.resolve(null),
      ]);
      const usageSnapshot =
        (usageSnapshots as ReadonlyArray<ServerProviderUsageSnapshot> | null)?.find(
          (snapshot) =>
            snapshot.provider === provider &&
            (snapshot.instanceId ?? snapshot.provider) === (providerInstanceId ?? provider),
        ) ?? null;
      const options = activeThread.modelSelection.options as
        | { readonly reasoningEffort?: string }
        | undefined;
      const effort = options?.reasoningEffort ?? null;
      const capturedAt = new Date().toISOString();
      const result = buildAppSlashCommandResult({
        command: parsed.command,
        args: parsed.args,
        provider,
        capturedAt,
        usageSnapshot,
        contributions,
        mcpStatus,
        contextWindow,
        model: modelLabel ?? activeThread.modelSelection.model,
        effort,
        configRows: [
          { key: "model", value: modelLabel ?? activeThread.modelSelection.model },
          { key: "effort", value: effort ?? "default" },
          { key: "runtimeMode", value: activeThread.runtimeMode },
          { key: "interactionMode", value: activeThread.interactionMode },
          { key: "envMode", value: activeThread.envMode ?? "local" },
          { key: "branch", value: activeThread.branch ?? "" },
          { key: "worktreePath", value: activeThread.worktreePath ?? "" },
        ],
      });
      try {
        await api.orchestration.dispatchCommand({
          type: "thread.activity.append",
          commandId: newCommandId(),
          threadId: activeThread.id,
          activity: {
            id: EventId.makeUnsafe(randomUUID()),
            tone: "info",
            kind: APP_SLASH_COMMAND_RESULT_ACTIVITY_KIND,
            summary: `/${parsed.command} answered by Saint`,
            payload: JSON.parse(JSON.stringify(result)),
            turnId: null,
            createdAt: capturedAt,
          },
          createdAt: capturedAt,
        });
      } catch (error) {
        toastManager.add({
          type: "error",
          title: `Could not show /${parsed.command}`,
          description: error instanceof Error ? error.message : "Saint could not save the result.",
        });
      }
      return true;
    },
    [
      activeThread,
      clearComposerSlashDraft,
      contextWindow,
      hostId,
      isServerThread,
      modelLabel,
      provider,
      providerInstanceId,
      queryClient,
    ],
  );
}
