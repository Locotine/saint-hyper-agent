// FILE: useProviderModelCatalog.ts
// Purpose: Shared provider→model option catalog (static + custom + runtime-discovered)
//          for composer-like surfaces outside ChatView, e.g. the kanban new-task dialog.
// Layer: Web hooks
// Exports: useProviderModelCatalog, ProviderModelCatalog, modelQueryOptionsForProviderInstance

import type {
  ProviderAgentDescriptor,
  ProviderInstanceId,
  ProviderKind,
  ProviderListModelsResult,
  ProviderModelDescriptor,
} from "@saint/contracts";
import { LOCAL_HOST_ID, type HostId } from "@saint/shared/hostId";
import { type QueryClient, useQueries, useQuery, useQueryClient } from "@tanstack/react-query";
import { useCallback, useEffect, useMemo } from "react";

import {
  getAppModelOptions,
  getCustomModelsForProviderInstance,
  getCustomModelsByProvider,
  getProviderInstanceOptions,
  getProviderStartOptions,
  useAppSettings,
} from "../appSettings";
import { resolveRuntimeModelDescriptor } from "../components/chat/runtimeModelCapabilities";
import { withHostKey } from "../lib/projectReactQuery";
import { resolveProviderInstancesForHost } from "../lib/providerAvailability";
import { serverConfigQueryOptions } from "../lib/serverReactQuery";
import {
  isInitialModelDiscoveryPending,
  prioritizeProviderModelDiscovery,
  providerAgentsQueryOptions,
  providerDiscoveryQueryKeys,
  providerModelsQueryOptions,
} from "../lib/providerDiscoveryReactQuery";
import { mergeDynamicModelOptions, type ProviderModelOption } from "../providerModelOptions";
import type { ProviderModelOptionsByProviderInstance } from "../components/chat/ProviderModelPicker";

export interface ProviderModelCatalog {
  refreshModels: (
    provider: ProviderKind,
    instanceId: ProviderInstanceId,
    refresh: "if-stale" | "now",
  ) => Promise<void>;
  customModelsByProvider: ReturnType<typeof getCustomModelsByProvider>;
  modelOptionsByProvider: Record<
    ProviderKind,
    ReadonlyArray<ProviderModelOption & { isCustom?: boolean }>
  >;
  modelOptionsByProviderInstance: ProviderModelOptionsByProviderInstance;
  /** Providers whose runtime model discovery is still pending (no usable list yet). */
  loadingModelProviders: Partial<Record<ProviderKind, boolean>>;
  /**
   * Runtime-discovered model descriptors per provider. Composer-style trait
   * controls (effort, fast mode, thinking, context window) are sourced from
   * these for codex/etc., so any surface that wants the effort picker
   * must feed them through (see {@link selectedRuntimeModel}).
   */
  runtimeModelsByProvider: Record<ProviderKind, ReadonlyArray<ProviderModelDescriptor>>;
  /** Account-local runtime descriptors; known accounts are empty until discovery resolves. */
  runtimeModelsByProviderInstance: Partial<
    Record<ProviderInstanceId, ReadonlyArray<ProviderModelDescriptor>>
  >;
  /** The runtime descriptor matching `selectedProvider` + its selected-model hint. */
  selectedRuntimeModel: ProviderModelDescriptor | undefined;
  /** Runtime-discovered agents/modes for the selected provider (opencode/claude/codex). */
  selectedRuntimeAgents: ReadonlyArray<ProviderAgentDescriptor>;
  /** Loading state used by the selected provider's bootstrap skeleton. */
  selectedProviderModelsLoading: boolean;
  /** Whether the selected provider requires and is still waiting on runtime models. */
  selectedProviderRuntimeModelDiscoveryPending: boolean;
  /** Discovery failure detail per provider (268 passthrough). */
  discoveryErrorsByProvider: Partial<Record<ProviderKind, string | undefined>>;
}

const EMPTY_PROVIDER_AGENTS: ReadonlyArray<ProviderAgentDescriptor> = [];
const EMPTY_CUSTOM_MODELS_BY_PROVIDER: ReturnType<typeof getCustomModelsByProvider> = {
  codex: [],
  claudeAgent: [],
  antigravity: [],
  opencode: [],
};

// Module scope: `useQueries` recombines whenever this function's identity changes.
function selectQueryData<Data>(
  results: ReadonlyArray<{ data: Data | undefined }>,
): Array<Data | undefined> {
  return results.map((result) => result.data);
}

const CWD_SCOPED_MODEL_DISCOVERY_PROVIDERS: ReadonlySet<ProviderKind> = new Set([
  "antigravity",
  "opencode",
]);

function readProviderOptionString(options: unknown, key: string): string | null {
  if (!options || typeof options !== "object" || Array.isArray(options)) {
    return null;
  }
  const value = (options as Record<string, unknown>)[key];
  return typeof value === "string" && value.trim().length > 0 ? value : null;
}

export function modelQueryOptionsForProviderInstance(input: {
  readonly settings: Parameters<typeof getProviderStartOptions>[0];
  readonly provider: ProviderKind;
  readonly instanceId: ProviderInstanceId;
  readonly cwd: string | null;
  readonly enabled: boolean;
  readonly refresh?: "if-stale" | "now";
  readonly hostId?: HostId;
}) {
  const hostId = input.hostId ?? LOCAL_HOST_ID;
  // Binary paths, homes and accounts in settings name files on this computer.
  const providerOptions =
    hostId === LOCAL_HOST_ID
      ? getProviderStartOptions(input.settings, input.instanceId)?.[input.provider]
      : undefined;
  return providerModelsQueryOptions({
    ...(hostId === LOCAL_HOST_ID ? {} : { hostId }),
    provider: input.provider,
    instanceId: input.instanceId,
    binaryPath: readProviderOptionString(providerOptions, "binaryPath"),
    homePath: readProviderOptionString(providerOptions, "homePath"),
    shadowHomePath: readProviderOptionString(providerOptions, "shadowHomePath"),
    accountId: readProviderOptionString(providerOptions, "accountId"),
    cwd: CWD_SCOPED_MODEL_DISCOVERY_PROVIDERS.has(input.provider) ? input.cwd : null,
    enabled: input.enabled,
    ...(input.refresh ? { refresh: input.refresh, priority: "foreground" } : {}),
  });
}

export async function refreshProviderInstanceModels(
  input: Pick<
    Parameters<typeof modelQueryOptionsForProviderInstance>[0],
    "settings" | "provider" | "instanceId" | "cwd" | "hostId"
  > & {
    readonly queryClient: QueryClient;
    readonly refresh: "if-stale" | "now";
  },
): Promise<void> {
  const { queryClient, ...query } = input;
  const options = modelQueryOptionsForProviderInstance({ ...query, enabled: true });
  const releasePriority = prioritizeProviderModelDiscovery(options.queryKey);
  try {
    // A prefetch already running may return a stale snapshot or fail. Wait
    // for it without losing the interactive read's priority or refresh intent.
    const wasFetching = queryClient.getQueryState(options.queryKey)?.fetchStatus === "fetching";
    if (wasFetching) {
      await queryClient.fetchQuery({ ...options, retry: false }).catch(() => undefined);
    }
    const result = await queryClient.fetchQuery({
      ...options,
      // A recent client snapshot may still be stale on the server. Explicit
      // reads must reach its freshness/single-flight gate, which owns reuse.
      staleTime: 0,
      retry: false,
    });
    if (result.error) throw new Error(result.error);
  } finally {
    releasePriority?.();
  }
}

function modelDiscoveryError(
  resultError: string | undefined,
  queryError: unknown,
): string | undefined {
  if (resultError) {
    return resultError;
  }
  if (queryError instanceof Error) {
    return queryError.message;
  }
  return typeof queryError === "string" ? queryError : undefined;
}

export function useProviderModelCatalog(input: {
  selectedProvider: ProviderKind;
  selectedProviderInstanceId?: ProviderInstanceId | null;
  /**
   * Enables discovery for the on-demand providers (antigravity/opencode)
   * even when they are not selected — pass the picker's open state so their lists
   * are warm by the time the user browses them.
   */
  discoveryEnabled: boolean;
  /** Effective cwd for providers whose model catalog can be extended by project resources. */
  cwd?: string | null;
  /** Per-provider selected-model hints so an unknown selection still lists itself. */
  modelHintByProvider?: Partial<Record<ProviderKind, string | null>>;
  /**
   * Restrict background discovery to the providers used by a non-picker surface.
   * Picker surfaces can omit this — or pass undefined — to use the
   * visible-provider list from settings.
   */
  prefetchProviders?: ReadonlyArray<ProviderKind> | undefined;
  /** Preserve eager Claude/Codex agent discovery on surfaces that already prefetch both. */
  agentDiscoveryPolicy?: "selected" | "eager-core";
  /** The host whose providers are listed; this computer by default. */
  hostId?: HostId;
}): ProviderModelCatalog {
  const catalogHostId = input.hostId ?? LOCAL_HOST_ID;
  const { selectedProvider, selectedProviderInstanceId, discoveryEnabled, modelHintByProvider } =
    input;
  const agentDiscoveryPolicy = input.agentDiscoveryPolicy ?? "selected";
  const discoveryCwd = input.cwd ?? null;
  const { settings, serverSettings } = useAppSettings();
  const queryClient = useQueryClient();
  const refreshModels = useCallback<ProviderModelCatalog["refreshModels"]>(
    (provider, instanceId, refresh) =>
      refreshProviderInstanceModels({
        queryClient,
        hostId: catalogHostId,
        settings,
        provider,
        instanceId,
        cwd: discoveryCwd,
        refresh,
      }),
    [catalogHostId, queryClient, settings, discoveryCwd],
  );
  const remoteServerConfigQuery = useQuery({
    ...serverConfigQueryOptions(catalogHostId),
    enabled: catalogHostId !== LOCAL_HOST_ID,
  });
  // Local custom models only belong to this computer; remote hosts use their own server catalog.
  const customModelsByProvider = useMemo(
    () =>
      catalogHostId === LOCAL_HOST_ID
        ? getCustomModelsByProvider(settings)
        : EMPTY_CUSTOM_MODELS_BY_PROVIDER,
    [catalogHostId, settings],
  );
  const localProviderInstances = useMemo(() => getProviderInstanceOptions(settings), [settings]);
  const providerInstances = useMemo(
    () =>
      catalogHostId === LOCAL_HOST_ID
        ? localProviderInstances
        : resolveProviderInstancesForHost({
            hostId: catalogHostId,
            localProviderInstances,
            providerStatuses: remoteServerConfigQuery.data?.providers ?? [],
          }),
    [catalogHostId, localProviderInstances, remoteServerConfigQuery.data?.providers],
  );
  // Callers without an explicit instance selection route to the provider's
  // default instance, so that is the only instance discovery must warm.
  const effectiveSelectedInstanceId = (selectedProviderInstanceId?.trim() ||
    selectedProvider) as ProviderInstanceId;
  const instanceModelData = useQueries({
    queries: providerInstances.map((instance) =>
      modelQueryOptionsForProviderInstance({
        hostId: catalogHostId,
        settings,
        provider: instance.provider,
        instanceId: instance.instanceId,
        cwd: discoveryCwd,
        // Keep the closed picker scoped to the active account. Enabling every
        // instance would fan model discovery out across all configured accounts.
        enabled: discoveryEnabled || effectiveSelectedInstanceId === instance.instanceId,
      }),
    ),
    // Only the data is read. `useQueries` otherwise returns a new array on every render,
    // which rebuilt every instance's model options (and re-rendered the model picker) on
    // every keystroke and streamed token; the combined result keeps its identity while
    // the data is unchanged.
    combine: selectQueryData,
  });
  const dynamicModelsByProviderInstance = useMemo(() => {
    const byInstance: Partial<Record<ProviderInstanceId, ProviderListModelsResult>> = {};
    providerInstances.forEach((instance, index) => {
      const data = instanceModelData[index];
      if (data) {
        byInstance[instance.instanceId] = data;
      }
    });
    return byInstance;
  }, [instanceModelData, providerInstances]);
  const hiddenProviderSet = useMemo(
    () => new Set<ProviderKind>(settings.hiddenProviders),
    [settings.hiddenProviders],
  );
  const selectedInstanceQueryOption = (
    provider: ProviderKind,
  ): { readonly instanceId: ProviderInstanceId } => {
    const instanceId =
      selectedProvider === provider ? selectedProviderInstanceId?.trim() : undefined;
    return { instanceId: instanceId || provider };
  };
  const prefetchProviderSet = useMemo(
    () =>
      input.prefetchProviders === undefined ? null : new Set<ProviderKind>(input.prefetchProviders),
    [input.prefetchProviders],
  );
  const shouldDiscoverProvider = (
    provider: ProviderKind,
    prefetchRequested = discoveryEnabled,
  ): boolean => {
    // The enabled flag is a short-circuit, not a precondition. `serverSettings` is
    // undefined while the settings query is in flight and stays undefined if it
    // fails — and it never refetches on its own (`staleTime: Infinity`). Treating
    // that as "disabled" would silence discovery for every provider, including the
    // selected one, which is precisely the "my model disappeared" symptom. Mirrors
    // the server-side fallback in ProviderDiscoveryService.listModels.
    if (catalogHostId === LOCAL_HOST_ID && serverSettings?.providers[provider]?.enabled === false) {
      return false;
    }
    if (provider === selectedProvider) {
      return true;
    }
    if (!prefetchRequested) {
      return false;
    }
    return (
      prefetchProviderSet?.has(provider) ??
      (catalogHostId !== LOCAL_HOST_ID
        ? providerInstances.some((instance) => instance.provider === provider && instance.enabled)
        : !hiddenProviderSet.has(provider))
    );
  };

  const claudeModelDiscoveryEnabled = shouldDiscoverProvider("claudeAgent");
  const codexModelDiscoveryEnabled = shouldDiscoverProvider("codex");
  const antigravityModelDiscoveryEnabled = shouldDiscoverProvider("antigravity");
  const openCodeModelDiscoveryEnabled = shouldDiscoverProvider("opencode");

  const queryOptionsForProvider = (provider: ProviderKind, enabled: boolean) => {
    const selectedInstanceId =
      selectedProvider === provider ? selectedProviderInstanceId?.trim() : undefined;
    const instance =
      providerInstances.find(
        (candidate) =>
          candidate.provider === provider && candidate.instanceId === selectedInstanceId,
      ) ??
      providerInstances.find(
        (candidate) => candidate.provider === provider && candidate.instanceId === provider,
      ) ??
      providerInstances.find((candidate) => candidate.provider === provider);
    return modelQueryOptionsForProviderInstance({
      hostId: catalogHostId,
      settings,
      provider,
      instanceId: instance?.instanceId ?? provider,
      cwd: discoveryCwd,
      enabled,
    });
  };

  const modelQueryOptionsByProvider = {
    claudeAgent: queryOptionsForProvider("claudeAgent", claudeModelDiscoveryEnabled),
    codex: queryOptionsForProvider("codex", codexModelDiscoveryEnabled),
    antigravity: queryOptionsForProvider("antigravity", antigravityModelDiscoveryEnabled),
    opencode: queryOptionsForProvider("opencode", openCodeModelDiscoveryEnabled),
  } as const;

  const claudeDynamicModelsQuery = useQuery(modelQueryOptionsByProvider.claudeAgent);
  const codexDynamicModelsQuery = useQuery(modelQueryOptionsByProvider.codex);
  const antigravityModelsQuery = useQuery(modelQueryOptionsByProvider.antigravity);
  const openCodeDynamicModelsQuery = useQuery(modelQueryOptionsByProvider.opencode);

  const [
    ,
    ,
    modelProvider,
    modelInstanceId,
    modelBinaryPath,
    modelCwd,
    modelHomePath,
    modelShadowHomePath,
    modelAccountId,
  ] = modelQueryOptionsByProvider[selectedProvider].queryKey;
  const selectedProviderModelsQueryKey = useMemo(
    () =>
      withHostKey(
        providerDiscoveryQueryKeys.models(
          modelProvider,
          modelBinaryPath,
          modelCwd,
          modelHomePath,
          modelShadowHomePath,
          modelAccountId,
          modelInstanceId,
        ),
        catalogHostId,
      ),
    [
      catalogHostId,
      modelProvider,
      modelInstanceId,
      modelBinaryPath,
      modelHomePath,
      modelShadowHomePath,
      modelAccountId,
      modelCwd,
    ],
  );

  const selectedProviderModelsEnabled = modelQueryOptionsByProvider[selectedProvider].enabled;

  // Keep foreground ownership out of queryFn options: retries can outlive
  // the selection that started them. The effect owns the current priority.
  useEffect(() => {
    if (!selectedProviderModelsEnabled) return;
    return prioritizeProviderModelDiscovery(selectedProviderModelsQueryKey);
  }, [selectedProviderModelsQueryKey, selectedProviderModelsEnabled]);

  // Agent/mode discovery (opencode "Agent" picker, claude/codex subagents).
  const claudeDynamicAgentsQuery = useQuery(
    providerAgentsQueryOptions({
      provider: "claudeAgent",
      hostId: catalogHostId,
      ...selectedInstanceQueryOption("claudeAgent"),
      enabled: shouldDiscoverProvider("claudeAgent", agentDiscoveryPolicy === "eager-core"),
    }),
  );
  const codexDynamicAgentsQuery = useQuery(
    providerAgentsQueryOptions({
      provider: "codex",
      hostId: catalogHostId,
      ...selectedInstanceQueryOption("codex"),
      enabled: shouldDiscoverProvider("codex", agentDiscoveryPolicy === "eager-core"),
    }),
  );
  const openCodeDynamicAgentsQuery = useQuery(
    providerAgentsQueryOptions({
      provider: "opencode",
      hostId: catalogHostId,
      ...selectedInstanceQueryOption("opencode"),
      // A binary path in this computer's settings means nothing on a remote host.
      binaryPath:
        catalogHostId === LOCAL_HOST_ID
          ? readProviderOptionString(
              getProviderStartOptions(settings, selectedInstanceQueryOption("opencode").instanceId)
                ?.opencode,
              "binaryPath",
            )
          : null,
      cwd: discoveryCwd,
      enabled: openCodeModelDiscoveryEnabled,
    }),
  );

  const hasResolvedOpenCodeModelDiscovery =
    (openCodeDynamicModelsQuery.data?.source === "opencode-cli" ||
      openCodeDynamicModelsQuery.data?.source === "opencode") &&
    (openCodeDynamicModelsQuery.data.models.length ?? 0) > 0;
  const openCodeModelDiscoveryPending =
    openCodeModelDiscoveryEnabled &&
    !hasResolvedOpenCodeModelDiscovery &&
    isInitialModelDiscoveryPending(openCodeDynamicModelsQuery);
  const antigravityModelDiscoveryPending =
    antigravityModelDiscoveryEnabled &&
    !(
      antigravityModelsQuery.data?.source === "antigravity.cli" &&
      (antigravityModelsQuery.data.models.length ?? 0) > 0
    ) &&
    isInitialModelDiscoveryPending(antigravityModelsQuery);

  const modelOptionsByProvider = useMemo(() => {
    const staticOptions: Record<ProviderKind, ReturnType<typeof getAppModelOptions>> = {
      codex: getAppModelOptions("codex", customModelsByProvider.codex, modelHintByProvider?.codex),
      claudeAgent: getAppModelOptions(
        "claudeAgent",
        customModelsByProvider.claudeAgent,
        modelHintByProvider?.claudeAgent,
      ),
      antigravity: getAppModelOptions(
        "antigravity",
        customModelsByProvider.antigravity,
        modelHintByProvider?.antigravity,
      ),
      opencode: getAppModelOptions(
        "opencode",
        customModelsByProvider.opencode,
        modelHintByProvider?.opencode,
      ),
    };
    const result: Record<
      ProviderKind,
      ReadonlyArray<ProviderModelOption & { isCustom?: boolean }>
    > = { ...staticOptions };
    const dynamicSources: Record<ProviderKind, typeof claudeDynamicModelsQuery.data> = {
      claudeAgent: claudeDynamicModelsQuery.data,
      codex: codexDynamicModelsQuery.data,
      antigravity: antigravityModelsQuery.data,
      opencode: openCodeDynamicModelsQuery.data,
    };
    for (const provider of ["claudeAgent", "codex", "antigravity", "opencode"] as const) {
      const discovery = dynamicSources[provider];
      const dynamicModels = discovery?.models;
      const hasCodexCatalog =
        provider === "codex" &&
        discovery?.source === "codex-app-server" &&
        discovery.error === undefined;
      if (dynamicModels && (dynamicModels.length > 0 || hasCodexCatalog)) {
        result[provider] = mergeDynamicModelOptions({
          provider,
          staticOptions: staticOptions[provider],
          dynamicModels,
        });
      }
    }
    return result;
  }, [
    antigravityModelsQuery.data,
    claudeDynamicModelsQuery.data,
    codexDynamicModelsQuery.data,
    customModelsByProvider,
    modelHintByProvider,
    openCodeDynamicModelsQuery.data,
  ]);

  const modelOptionsByProviderInstance = useMemo<ProviderModelOptionsByProviderInstance>(() => {
    const selectedInstanceId = (selectedProviderInstanceId?.trim() ||
      selectedProvider) as ProviderInstanceId;
    const byInstance: ProviderModelOptionsByProviderInstance = {};
    for (const instance of providerInstances) {
      const customModels =
        catalogHostId === LOCAL_HOST_ID
          ? getCustomModelsForProviderInstance(settings, instance)
          : [];
      const selectedModelHint =
        instance.provider === selectedProvider && instance.instanceId === selectedInstanceId
          ? modelHintByProvider?.[instance.provider]
          : null;
      const staticOptions = getAppModelOptions(instance.provider, customModels, selectedModelHint);
      const discovery = dynamicModelsByProviderInstance[instance.instanceId];
      const dynamicModels = discovery?.models;
      const hasCodexCatalog =
        instance.provider === "codex" &&
        discovery?.source === "codex-app-server" &&
        discovery.error === undefined;
      byInstance[instance.instanceId] =
        dynamicModels && (dynamicModels.length > 0 || hasCodexCatalog)
          ? mergeDynamicModelOptions({
              provider: instance.provider,
              staticOptions,
              dynamicModels,
            })
          : staticOptions;
    }
    return byInstance;
  }, [
    catalogHostId,
    dynamicModelsByProviderInstance,
    modelHintByProvider,
    providerInstances,
    selectedProvider,
    selectedProviderInstanceId,
    settings,
  ]);

  const loadingModelProviders = useMemo<Partial<Record<ProviderKind, boolean>>>(
    () => ({
      antigravity: antigravityModelDiscoveryPending,
      opencode: openCodeModelDiscoveryPending,
    }),
    [antigravityModelDiscoveryPending, openCodeModelDiscoveryPending],
  );

  const runtimeModelsByProvider = useMemo<
    Record<ProviderKind, ReadonlyArray<ProviderModelDescriptor>>
  >(
    () => ({
      claudeAgent: claudeDynamicModelsQuery.data?.models ?? [],
      codex: codexDynamicModelsQuery.data?.models ?? [],
      antigravity: antigravityModelsQuery.data?.models ?? [],
      opencode: openCodeDynamicModelsQuery.data?.models ?? [],
    }),
    [
      antigravityModelsQuery.data?.models,
      claudeDynamicModelsQuery.data?.models,
      codexDynamicModelsQuery.data?.models,
      openCodeDynamicModelsQuery.data?.models,
    ],
  );

  const runtimeModelsByProviderInstance = useMemo(() => {
    const byInstance: Partial<Record<ProviderInstanceId, ReadonlyArray<ProviderModelDescriptor>>> =
      {};
    for (const instance of providerInstances) {
      // A configured account without discovery must not fall back to a sibling's
      // runtime metadata. Its static/custom model options remain available above.
      byInstance[instance.instanceId] =
        dynamicModelsByProviderInstance[instance.instanceId]?.models ?? [];
    }
    return byInstance;
  }, [dynamicModelsByProviderInstance, providerInstances]);

  const selectedRuntimeModel = useMemo(
    () =>
      resolveRuntimeModelDescriptor({
        provider: selectedProvider,
        model: modelHintByProvider?.[selectedProvider] ?? null,
        runtimeModels: runtimeModelsByProvider[selectedProvider],
      }),
    [modelHintByProvider, runtimeModelsByProvider, selectedProvider],
  );

  const selectedDynamicAgents =
    selectedProvider === "claudeAgent"
      ? (claudeDynamicAgentsQuery.data?.agents ?? EMPTY_PROVIDER_AGENTS)
      : selectedProvider === "opencode"
        ? (openCodeDynamicAgentsQuery.data?.agents ?? EMPTY_PROVIDER_AGENTS)
        : (codexDynamicAgentsQuery.data?.agents ?? EMPTY_PROVIDER_AGENTS);
  const selectedRuntimeAgents = useMemo<ReadonlyArray<ProviderAgentDescriptor>>(
    () =>
      selectedDynamicAgents.map((agent) =>
        agent.description
          ? { name: agent.name, displayName: agent.displayName, description: agent.description }
          : { name: agent.name, displayName: agent.displayName },
      ),
    [selectedDynamicAgents],
  );

  // Discovery failures per provider, surfaced as a subtle inline note by the
  // model pickers.
  const discoveryErrorsByProvider = useMemo(
    () => ({
      claudeAgent: claudeDynamicModelsQuery.data?.error,
      codex: codexDynamicModelsQuery.data?.error,
      antigravity: modelDiscoveryError(
        antigravityModelsQuery.data?.error,
        antigravityModelsQuery.error,
      ),
      opencode: modelDiscoveryError(
        openCodeDynamicModelsQuery.data?.error,
        openCodeDynamicModelsQuery.error,
      ),
    }),
    [
      antigravityModelsQuery.data?.error,
      antigravityModelsQuery.error,
      claudeDynamicModelsQuery.data?.error,
      codexDynamicModelsQuery.data?.error,
      openCodeDynamicModelsQuery.data?.error,
      openCodeDynamicModelsQuery.error,
    ],
  );

  const selectedProviderRuntimeModelDiscoveryPending =
    loadingModelProviders[selectedProvider] ?? false;
  const selectedProviderModelsQuery =
    selectedProvider === "claudeAgent"
      ? claudeDynamicModelsQuery
      : selectedProvider === "codex"
        ? codexDynamicModelsQuery
        : selectedProvider === "antigravity"
          ? antigravityModelsQuery
          : openCodeDynamicModelsQuery;
  const selectedProviderModelsLoading =
    selectedProviderRuntimeModelDiscoveryPending ||
    (loadingModelProviders[selectedProvider] === undefined &&
      (selectedProviderModelsQuery.isLoading ||
        (selectedProviderModelsQuery.isFetching &&
          selectedProviderModelsQuery.data === undefined)));

  return useMemo(
    () => ({
      refreshModels,
      customModelsByProvider,
      modelOptionsByProvider,
      modelOptionsByProviderInstance,
      loadingModelProviders,
      runtimeModelsByProvider,
      runtimeModelsByProviderInstance,
      selectedRuntimeModel,
      selectedRuntimeAgents,
      selectedProviderModelsLoading,
      selectedProviderRuntimeModelDiscoveryPending,
      discoveryErrorsByProvider,
    }),
    [
      refreshModels,
      customModelsByProvider,
      discoveryErrorsByProvider,
      loadingModelProviders,
      modelOptionsByProvider,
      modelOptionsByProviderInstance,
      runtimeModelsByProvider,
      runtimeModelsByProviderInstance,
      selectedProviderModelsLoading,
      selectedProviderRuntimeModelDiscoveryPending,
      selectedRuntimeAgents,
      selectedRuntimeModel,
    ],
  );
}
