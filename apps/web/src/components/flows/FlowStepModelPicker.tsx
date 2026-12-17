// FILE: FlowStepModelPicker.tsx
// Purpose: Reusable provider/model picker for an individual flow step (both in the template
//          starter on FlowsIndexView and in the Canvas DraftInspector on FlowView).
// Layer: Web flow component
// Exports: FlowStepModelPicker

import type { ModelSelection, ProviderKind } from "@saint/contracts";
import { useQuery } from "@tanstack/react-query";
import { useMemo, useState } from "react";

import {
  getProviderInstanceOptions,
  resolveSelectableProviderInstanceId,
  useAppSettings,
} from "~/appSettings";
import { ModelEffortPicker } from "~/components/chat/ModelEffortPicker";
import { ProviderModelPicker } from "~/components/chat/ProviderModelPicker";
import { resolveRuntimeModelDescriptor } from "~/components/chat/runtimeModelCapabilities";
import { useProviderModelCatalog } from "~/hooks/useProviderModelCatalog";
import { useProviderStatusesForLocalConfig } from "~/hooks/useProviderStatusesForLocalConfig";
import { resolveProviderDiscoveryCwd } from "~/lib/providerDiscovery";
import { serverConfigQueryOptions } from "~/lib/serverReactQuery";
import { cn } from "~/lib/utils";
import { buildModelSelection } from "~/providerModelOptions";

function resolvePrefetchProviders(
  pickerOpen: boolean,
  selectedProvider: ProviderKind,
): ReadonlyArray<ProviderKind> | undefined {
  return pickerOpen ? undefined : [selectedProvider];
}

export function FlowStepModelPicker({
  selection,
  defaultSelection,
  projectCwd,
  onChange,
  compact = false,
  disabled = false,
  hideReset = false,
  className,
}: {
  /** Explicit per-step model override, or null when inheriting the flow/project default. */
  readonly selection: ModelSelection | null;
  readonly defaultSelection: ModelSelection;
  readonly projectCwd: string;
  readonly onChange: (next: ModelSelection | null) => void;
  readonly compact?: boolean;
  readonly disabled?: boolean;
  readonly hideReset?: boolean;
  readonly className?: string;
}) {
  const { settings } = useAppSettings();
  const providerStatuses = useProviderStatusesForLocalConfig();
  const serverConfigQuery = useQuery(serverConfigQueryOptions());
  const [pickerOpen, setPickerOpen] = useState(false);

  const effectiveSelection = selection ?? defaultSelection;
  const providerInstances = useMemo(() => getProviderInstanceOptions(settings), [settings]);
  const selectedProviderInstanceId = useMemo(
    () =>
      resolveSelectableProviderInstanceId(
        settings,
        effectiveSelection.provider,
        effectiveSelection.instanceId,
      ),
    [effectiveSelection.instanceId, effectiveSelection.provider, settings],
  );

  const {
    modelOptionsByProvider,
    modelOptionsByProviderInstance,
    loadingModelProviders,
    discoveryErrorsByProvider,
    runtimeModelsByProvider,
    runtimeModelsByProviderInstance,
  } = useProviderModelCatalog({
    selectedProvider: effectiveSelection.provider,
    selectedProviderInstanceId,
    discoveryEnabled: pickerOpen,
    prefetchProviders: resolvePrefetchProviders(pickerOpen, effectiveSelection.provider),
    cwd: resolveProviderDiscoveryCwd({
      activeThreadWorktreePath: null,
      activeProjectCwd: projectCwd.length > 0 ? projectCwd : null,
      serverCwd: serverConfigQuery.data?.cwd ?? null,
    }),
    modelHintByProvider: { [effectiveSelection.provider]: effectiveSelection.model },
  });

  return (
    <div className={cn("flex flex-wrap items-center gap-2", className)}>
      <ProviderModelPicker
        compact={compact}
        disabled={disabled}
        provider={effectiveSelection.provider}
        model={effectiveSelection.model}
        lockedProvider={null}
        providers={providerStatuses}
        modelOptionsByProvider={modelOptionsByProvider}
        modelOptionsByProviderInstance={modelOptionsByProviderInstance}
        providerInstances={providerInstances}
        selectedProviderInstanceId={selectedProviderInstanceId}
        loadingModelProviders={loadingModelProviders}
        discoveryErrorsByProvider={discoveryErrorsByProvider}
        hiddenProviders={settings.hiddenProviders}
        providerOrder={settings.providerOrder}
        open={pickerOpen}
        onOpenChange={setPickerOpen}
        onProviderModelChange={(provider, model, instanceId) => {
          const resolvedInstanceId = instanceId ?? provider;
          const runtimeModel = resolveRuntimeModelDescriptor({
            provider,
            model,
            runtimeModels:
              runtimeModelsByProviderInstance[resolvedInstanceId] ??
              (resolvedInstanceId === selectedProviderInstanceId
                ? runtimeModelsByProvider[provider]
                : undefined),
          });
          onChange(
            buildModelSelection(provider, model, undefined, runtimeModel?.supportsAutoMode, {
              instanceId: resolvedInstanceId,
            }),
          );
        }}
      />
      <ModelEffortPicker
        selection={effectiveSelection}
        projectCwd={projectCwd.length > 0 ? projectCwd : null}
        disabled={disabled}
        onChange={(next) => onChange(next)}
      />
      {hideReset ? null : selection !== null ? (
        <button
          type="button"
          disabled={disabled}
          className={cn(
            "shrink-0 text-ui-xs text-muted-foreground transition-colors hover:text-foreground",
            disabled && "cursor-default opacity-50 hover:text-muted-foreground",
          )}
          onClick={() => onChange(null)}
        >
          Use default
        </button>
      ) : (
        <span className="shrink-0 text-ui-xs text-muted-foreground">Default</span>
      )}
    </div>
  );
}
