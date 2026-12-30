import {
  type ProjectEntry,
  type ProviderInstanceId,
  type ProviderKind,
  type ProviderMentionReference,
  type ProviderNativeCommandDescriptor,
  type ProviderPluginDescriptor,
  type ProviderSkillDescriptor,
  type ProviderStartOptions,
  ThreadId,
} from "@saint/contracts";
import { useDebouncedValue } from "@tanstack/react-pacer";
import { hashKey, type QueryKey, useQuery, useQueryClient } from "@tanstack/react-query";
import { LOCAL_HOST_ID } from "@saint/shared/hostId";
import { useHostId } from "~/hosts/hostScope";
import { useEffect, useMemo } from "react";
import { useStableCallback } from "~/hooks/useStableCallback";
import { isLocalFolderMentionQuery } from "~/lib/localFolderMentions";
import { projectSearchEntriesQueryOptions } from "~/lib/projectReactQuery";
import {
  providerCommandsQueryOptions,
  providerComposerCapabilitiesQueryOptions,
  providerPluginsQueryOptions,
  providerSkillsQueryOptions,
  supportsNativeSlashCommandDiscovery,
  supportsPluginDiscovery,
  supportsSkillDiscovery,
  supportsThreadCompaction,
} from "~/lib/providerDiscoveryReactQuery";
import { type ComposerTrigger } from "../../composer-logic";
import {
  hasProviderNativeSlashCommand,
  providerSupportsTextNativeReviewCommand,
} from "../../composerSlashCommands";

const EMPTY_PROJECT_ENTRIES: ProjectEntry[] = [];
const EMPTY_PROVIDER_NATIVE_COMMANDS: ProviderNativeCommandDescriptor[] = [];
const EMPTY_PROVIDER_SKILLS: ProviderSkillDescriptor[] = [];
type ComposerPluginSuggestion = {
  plugin: ProviderPluginDescriptor;
  mention: ProviderMentionReference;
};

const EMPTY_COMPOSER_PLUGIN_SUGGESTIONS: ComposerPluginSuggestion[] = [];
const COMPOSER_PATH_QUERY_DEBOUNCE_MS = 120;
interface ComposerDiscoveryInput {
  threadId: ThreadId;
  selectedProvider: ProviderKind;
  selectedProviderInstanceId: ProviderInstanceId;
  composerTrigger: ComposerTrigger | null;
  composerCommandPicker: "fork-target" | "review-target" | null;
  providerModelDiscoveryCwd: string | null;
  providerOptionsForDispatch: ProviderStartOptions | undefined;
  gitCwd: string | null;
  discoverNativeCompaction?: boolean;
}

/** Fetches ahead once the chat has settled, so that opening it never waits for this. */
const PREFETCH_DELAY_MS = 250;

function usePrefetchWhenIdle(queryKey: QueryKey, enabled: boolean, prefetch: () => void): void {
  const run = useStableCallback(prefetch);
  const key = hashKey(queryKey);
  useEffect(() => {
    if (!enabled) return;
    const timer = setTimeout(run, PREFETCH_DELAY_MS);
    return () => clearTimeout(timer);
  }, [enabled, key, run]);
}

export function useComposerDiscovery({
  threadId,
  selectedProvider,
  selectedProviderInstanceId,
  composerTrigger,
  composerCommandPicker,
  providerModelDiscoveryCwd,
  providerOptionsForDispatch,
  gitCwd,
  discoverNativeCompaction,
}: ComposerDiscoveryInput) {
  const hostId = useHostId();
  const queryClient = useQueryClient();
  const composerTriggerKind = composerTrigger?.kind ?? null;
  const mentionTriggerQuery = composerTrigger?.kind === "mention" ? composerTrigger.query : "";
  const isMentionTrigger = composerTriggerKind === "mention";

  // This computer's folders are not offered in a connected host's chat.
  const isLocalFolderBrowserOpen =
    hostId === LOCAL_HOST_ID &&
    composerCommandPicker === null &&
    isMentionTrigger &&
    isLocalFolderMentionQuery(mentionTriggerQuery);
  const isSkillTrigger = composerTriggerKind === "skill";
  const [debouncedPathQuery, composerPathQueryDebouncer] = useDebouncedValue(
    mentionTriggerQuery,
    { wait: COMPOSER_PATH_QUERY_DEBOUNCE_MS },
    (debouncerState) => ({ isPending: debouncerState.isPending }),
  );
  const effectiveMentionQuery = mentionTriggerQuery.length > 0 ? debouncedPathQuery : "";
  const composerSkillCwd = providerModelDiscoveryCwd;
  const providerComposerCapabilitiesQuery = useQuery(
    providerComposerCapabilitiesQueryOptions(selectedProvider, selectedProviderInstanceId, hostId),
  );
  const commandsOptions = providerCommandsQueryOptions({
    hostId,
    provider: selectedProvider,
    instanceId: selectedProviderInstanceId,
    cwd: composerSkillCwd,
    threadId,
    binaryPath:
      (selectedProvider === "opencode" ? providerOptionsForDispatch?.opencode?.binaryPath : null) ??
      null,
    serverUrl:
      (selectedProvider === "opencode" ? providerOptionsForDispatch?.opencode?.serverUrl : null) ??
      null,
    experimentalWebSockets:
      selectedProvider === "opencode"
        ? providerOptionsForDispatch?.opencode?.experimentalWebSockets
        : undefined,
    enabled:
      (composerTriggerKind === "slash-command" ||
        composerTriggerKind === "slash-model" ||
        discoverNativeCompaction === true) &&
      supportsNativeSlashCommandDiscovery(providerComposerCapabilitiesQuery.data) &&
      composerSkillCwd !== null,
  });
  const providerCommandsQuery = useQuery(commandsOptions);
  const canDiscoverProviderSkills = supportsSkillDiscovery(providerComposerCapabilitiesQuery.data);
  const skillsOptions = providerSkillsQueryOptions({
    hostId,
    provider: selectedProvider,
    instanceId: selectedProviderInstanceId,
    cwd: composerSkillCwd,
    threadId,
    enabled:
      (isSkillTrigger || composerTriggerKind === "slash-command") &&
      canDiscoverProviderSkills &&
      composerSkillCwd !== null,
  });
  const providerSkillsQuery = useQuery(skillsOptions);
  // The first "/" of a chat opens the whole menu at once, instead of the built-in commands first
  // and everything else when the provider (or a connected host) has answered.
  usePrefetchWhenIdle(
    commandsOptions.queryKey,
    composerSkillCwd !== null &&
      supportsNativeSlashCommandDiscovery(providerComposerCapabilitiesQuery.data),
    () => void queryClient.prefetchQuery(commandsOptions),
  );
  usePrefetchWhenIdle(
    skillsOptions.queryKey,
    composerSkillCwd !== null && canDiscoverProviderSkills,
    () => void queryClient.prefetchQuery(skillsOptions),
  );
  const providerPluginsQuery = useQuery(
    providerPluginsQueryOptions({
      hostId,
      provider: selectedProvider,
      instanceId: selectedProviderInstanceId,
      cwd: composerSkillCwd,
      threadId,
      enabled:
        supportsPluginDiscovery(providerComposerCapabilitiesQuery.data) &&
        composerSkillCwd !== null,
    }),
  );
  const workspaceEntriesQuery = useQuery(
    projectSearchEntriesQueryOptions({
      hostId,
      cwd: gitCwd,
      query: effectiveMentionQuery,
      enabled: isMentionTrigger && !isLocalFolderBrowserOpen,
      limit: 80,
    }),
  );
  const workspaceEntries = workspaceEntriesQuery.data?.entries ?? EMPTY_PROJECT_ENTRIES;

  // Keep plugin suggestions referentially stable so prompt-sync effects do not loop on rerender.
  const providerPlugins = useMemo(
    () =>
      providerPluginsQuery.data?.marketplaces.flatMap((marketplace) =>
        marketplace.plugins.map((plugin) => ({
          plugin,
          mention: {
            name: plugin.name,
            path: `plugin://${plugin.name}@${marketplace.name}`,
          } satisfies ProviderMentionReference,
        })),
      ) ?? EMPTY_COMPOSER_PLUGIN_SUGGESTIONS,
    [providerPluginsQuery.data],
  );
  const providerNativeCommands =
    providerCommandsQuery.data?.commands ?? EMPTY_PROVIDER_NATIVE_COMMANDS;
  const providerNativeCommandNames = useMemo(
    () => providerNativeCommands.map((command) => command.name),
    [providerNativeCommands],
  );
  const effectiveComposerTrigger = useMemo(() => {
    if (
      composerTrigger?.kind === "slash-model" &&
      hasProviderNativeSlashCommand(selectedProvider, providerNativeCommandNames, "model")
    ) {
      return {
        ...composerTrigger,
        kind: "slash-command" as const,
        query: "model",
      };
    }
    return composerTrigger;
  }, [composerTrigger, providerNativeCommandNames, selectedProvider]);
  const effectiveComposerTriggerKind = effectiveComposerTrigger?.kind ?? null;
  const supportsTextNativeReviewCommand = useMemo(
    () => providerSupportsTextNativeReviewCommand(selectedProvider, providerNativeCommands),
    [providerNativeCommands, selectedProvider],
  );
  const providerSkills = providerSkillsQuery.data?.skills ?? EMPTY_PROVIDER_SKILLS;

  const isComposerMenuLoading =
    (composerTriggerKind === "mention" &&
      ((mentionTriggerQuery.length > 0 && composerPathQueryDebouncer.state.isPending) ||
        workspaceEntriesQuery.isLoading ||
        workspaceEntriesQuery.isFetching ||
        providerPluginsQuery.isLoading ||
        providerPluginsQuery.isFetching)) ||
    (composerTriggerKind === "slash-command" &&
      (providerCommandsQuery.isLoading ||
        providerCommandsQuery.isFetching ||
        providerSkillsQuery.isLoading ||
        providerSkillsQuery.isFetching)) ||
    (composerTriggerKind === "skill" &&
      (providerComposerCapabilitiesQuery.isLoading ||
        providerComposerCapabilitiesQuery.isFetching ||
        providerSkillsQuery.isLoading ||
        providerSkillsQuery.isFetching));
  return {
    mentionTriggerQuery,
    isLocalFolderBrowserOpen,
    providerPlugins,
    providerNativeCommands,
    providerArtifacts: providerCommandsQuery.data?.artifacts,
    providerSkills,
    workspaceEntries,
    effectiveComposerTrigger,
    effectiveComposerTriggerKind,
    supportsTextNativeReviewCommand,
    isComposerMenuLoading,
    canCompactThread: supportsThreadCompaction(providerComposerCapabilitiesQuery.data),
    isNativeCommandDiscoveryPending:
      providerComposerCapabilitiesQuery.isPending ||
      (supportsNativeSlashCommandDiscovery(providerComposerCapabilitiesQuery.data) &&
        providerCommandsQuery.isPending) ||
      providerCommandsQuery.isFetching,
  };
}
