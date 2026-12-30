// FILE: ModelEffortPicker.tsx
// Purpose: Compact, reusable effort/thinking/variant picker for any ModelSelection surface
//          outside the chat composer (Flows, Automations, Cyber Security). Surfaces an
//          explicit unset state ("Select effort") when a model supports effort and none
//          has been chosen yet.
// Layer: Web chat UI component
// Exports: ModelEffortPicker

import type { ModelSelection, ProviderKind, ProviderModelDescriptor } from "@saint/contracts";
import { getModelSelectionEffortValue } from "@saint/shared/model";
import { useQuery } from "@tanstack/react-query";
import { useMemo, useState } from "react";

import { resolveSelectableProviderInstanceId, useAppSettings } from "~/appSettings";
import { ComposerPickerMenuPopup } from "~/components/chat/ComposerPickerMenuPopup";
import { getComposerTraitSelection } from "~/components/chat/composerTraits";
import { resolveRuntimeModelDescriptor } from "~/components/chat/runtimeModelCapabilities";
import { Button } from "~/components/ui/button";
import { Menu, MenuRadioGroup, MenuRadioItem, MenuTrigger } from "~/components/ui/menu";
import { useProviderModelCatalog } from "~/hooks/useProviderModelCatalog";
import { CentralIcon } from "~/lib/central-icons";
import { resolveProviderDiscoveryCwd } from "~/lib/providerDiscovery";
import { useHostId } from "~/hosts/hostScope";
import { serverConfigQueryOptions } from "~/lib/serverReactQuery";
import { cn } from "~/lib/utils";
import {
  buildModelSelection,
  buildNextProviderOptions,
  buildProviderOptionPatch,
} from "~/providerModelOptions";

function useResolvedRuntimeModel(input: {
  readonly selection: ModelSelection;
  readonly projectCwd: string | null;
  readonly providedRuntimeModel: ProviderModelDescriptor | null | undefined;
  readonly pickerOpen: boolean;
}): { readonly runtimeModel: ProviderModelDescriptor | undefined; readonly loading: boolean } {
  const { settings } = useAppSettings();
  const serverConfigQuery = useQuery(serverConfigQueryOptions(useHostId()));
  const selectedProviderInstanceId = useMemo(
    () =>
      resolveSelectableProviderInstanceId(
        settings,
        input.selection.provider,
        input.selection.instanceId,
      ),
    [input.selection.instanceId, input.selection.provider, settings],
  );
  const modelHintByProvider = useMemo<Partial<Record<ProviderKind, string | null>>>(
    () => ({ [input.selection.provider]: input.selection.model }),
    [input.selection.model, input.selection.provider],
  );
  const prefetchProviders = useMemo<ReadonlyArray<ProviderKind>>(
    () => [input.selection.provider],
    [input.selection.provider],
  );
  const { runtimeModelsByProvider, runtimeModelsByProviderInstance, loadingModelProviders } =
    useProviderModelCatalog({
      selectedProvider: input.selection.provider,
      selectedProviderInstanceId,
      discoveryEnabled: input.providedRuntimeModel === undefined && input.pickerOpen,
      prefetchProviders: input.providedRuntimeModel === undefined ? prefetchProviders : [],
      cwd: resolveProviderDiscoveryCwd({
        activeThreadWorktreePath: null,
        activeProjectCwd: input.projectCwd,
        serverCwd: serverConfigQuery.data?.cwd ?? null,
      }),
      modelHintByProvider,
    });
  if (input.providedRuntimeModel !== undefined) {
    return { runtimeModel: input.providedRuntimeModel ?? undefined, loading: false };
  }
  const runtimeModel = resolveRuntimeModelDescriptor({
    provider: input.selection.provider,
    model: input.selection.model,
    runtimeModels:
      runtimeModelsByProviderInstance[selectedProviderInstanceId] ??
      runtimeModelsByProvider[input.selection.provider],
  });
  return {
    runtimeModel,
    loading: loadingModelProviders[input.selection.provider] === true,
  };
}

export function ModelEffortPicker({
  selection,
  projectCwd,
  onChange,
  disabled = false,
  className,
  ariaLabel = "Reasoning effort",
  runtimeModel: providedRuntimeModel,
}: {
  readonly selection: ModelSelection;
  readonly projectCwd: string | null;
  readonly onChange: (next: ModelSelection) => void;
  readonly disabled?: boolean;
  readonly className?: string;
  readonly ariaLabel?: string;
  readonly runtimeModel?: ProviderModelDescriptor | null | undefined;
}) {
  const [open, setOpen] = useState(false);
  const { runtimeModel } = useResolvedRuntimeModel({
    selection,
    projectCwd,
    providedRuntimeModel,
    pickerOpen: open,
  });

  const traits = getComposerTraitSelection(
    selection.provider,
    selection.model,
    "",
    selection.options ?? undefined,
    runtimeModel,
  );
  const optionId = traits.primarySelectDescriptor?.id ?? null;
  const effortOptions = traits.effortLevels.filter(
    (option) => !traits.promptInjectedValues.includes(option.value),
  );

  if (optionId === null || effortOptions.length === 0) {
    return null;
  }

  const explicitValue = getModelSelectionEffortValue(selection);
  const isMissing = explicitValue === null;
  const selectedLabel =
    explicitValue !== null
      ? (effortOptions.find((option) => option.value === explicitValue)?.label ?? explicitValue)
      : "Select effort";

  const handleSelect = (value: string) => {
    const patch = buildProviderOptionPatch(selection.provider, optionId, value);
    const options = buildNextProviderOptions(
      selection.provider,
      selection.options ?? undefined,
      patch,
    );
    onChange(
      buildModelSelection(
        selection.provider,
        selection.model,
        options,
        selection.provider === "claudeAgent" ? selection.supportsAutoMode : undefined,
        { instanceId: selection.instanceId },
      ),
    );
  };

  return (
    <Menu open={open} onOpenChange={setOpen}>
      <MenuTrigger
        render={
          <Button
            type="button"
            variant="ghost"
            size="sm"
            disabled={disabled}
            aria-label={ariaLabel}
            aria-invalid={isMissing || undefined}
            className={cn(
              "h-8 gap-1.5 rounded-lg border px-2.5 text-ui-xs font-medium",
              isMissing
                ? "border-amber-500/60 text-amber-600 hover:bg-amber-500/10 dark:text-amber-400"
                : "border-border/60 text-foreground/90 hover:bg-accent/60",
              className,
            )}
          />
        }
      >
        <span className="truncate">{selectedLabel}</span>
        <CentralIcon name="chevron-down-small" className="size-3.5 shrink-0 opacity-60" />
      </MenuTrigger>
      <ComposerPickerMenuPopup align="start" className="min-w-44">
        <MenuRadioGroup value={explicitValue ?? ""} onValueChange={handleSelect}>
          {effortOptions.map((option) => (
            <MenuRadioItem key={option.value} value={option.value}>
              <span className="truncate">{option.label}</span>
            </MenuRadioItem>
          ))}
        </MenuRadioGroup>
      </ComposerPickerMenuPopup>
    </Menu>
  );
}
