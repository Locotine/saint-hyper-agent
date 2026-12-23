// FILE: DefaultModelSettingsRows.tsx
// Purpose: Settings rows for the model and effort every new chat starts with, listed from the
//          models the provider really offers rather than Saint's built-in catalog.
// Layer: Settings UI
// Exports: DefaultModelSettingsRows

import { AUTO_EFFORT_VALUE } from "@saint/contracts";
import { normalizeModelSlug, supportsAutoEffortRouting } from "@saint/shared/model";
import { useQuery } from "@tanstack/react-query";
import { useMemo } from "react";

import { type AppSettings, LAST_USED_MODEL_VALUE, MODEL_DEFAULT_EFFORT_VALUE } from "~/appSettings";
import {
  getRuntimeAwareModelCapabilities,
  resolveRuntimeModelDescriptor,
} from "~/components/chat/runtimeModelCapabilities";
import type { DefaultModelProvider } from "~/composerDraftModels";
import { useProviderModelCatalog } from "~/hooks/useProviderModelCatalog";
import { resolveProviderDiscoveryCwd } from "~/lib/providerDiscovery";
import { serverConfigQueryOptions } from "~/lib/serverReactQuery";
import {
  formatProviderModelOptionName,
  normalizeClaudeModelOptionSlug,
} from "~/providerModelOptions";
import { SelectItem } from "../ui/select";
import { SettingResetButton, SettingsSelectControl } from "./SettingControls";
import { SettingsRow } from "./SettingsPanelPrimitives";

export function DefaultModelSettingsRows({
  provider,
  settings,
  defaults,
  updateSettings,
}: {
  provider: DefaultModelProvider;
  settings: AppSettings;
  defaults: AppSettings;
  updateSettings: (patch: Partial<AppSettings>) => void;
}) {
  const savedModel = settings.defaultModel === LAST_USED_MODEL_VALUE ? null : settings.defaultModel;
  const serverConfigQuery = useQuery(serverConfigQueryOptions());
  const { modelOptionsByProvider, runtimeModelsByProvider } = useProviderModelCatalog({
    selectedProvider: provider,
    discoveryEnabled: false,
    cwd: resolveProviderDiscoveryCwd({
      activeThreadWorktreePath: null,
      activeProjectCwd: null,
      serverCwd: serverConfigQuery.data?.cwd ?? null,
    }),
  });
  const catalogOptions = modelOptionsByProvider[provider];
  const runtimeModels = runtimeModelsByProvider[provider];

  const options = useMemo(() => {
    // The shared catalog pads the fetched models with built-in ones; those are not known to
    // be on offer, so only fetched and user-added models are listed here.
    const fetchedSlugs = new Set<string>(
      runtimeModels.map((model) =>
        provider === "claudeAgent"
          ? normalizeClaudeModelOptionSlug(model)
          : (normalizeModelSlug(model.slug, provider) ?? model.slug),
      ),
    );
    const offered = catalogOptions.filter(
      (option) => option.isCustom === true || fetchedSlugs.has(option.slug),
    );
    // The saved model stays visible while the list loads, or once the provider drops it.
    return savedModel === null || offered.some((option) => option.slug === savedModel)
      ? offered
      : [
          {
            slug: savedModel,
            name: formatProviderModelOptionName({ provider, slug: savedModel }),
          },
          ...offered,
        ];
  }, [catalogOptions, provider, runtimeModels, savedModel]);

  const capabilitiesOf = (model: string) =>
    getRuntimeAwareModelCapabilities({
      provider,
      model,
      runtimeModel: resolveRuntimeModelDescriptor({ provider, model, runtimeModels }),
    });
  const selectedOption = options.find((option) => option.slug === savedModel);
  const selectedCapabilities = selectedOption ? capabilitiesOf(selectedOption.slug) : null;
  const effortLevels =
    selectedCapabilities && selectedCapabilities.reasoningEffortLevels.length > 0
      ? [
          ...(supportsAutoEffortRouting(provider, selectedCapabilities)
            ? [{ value: AUTO_EFFORT_VALUE, label: "Auto" }]
            : []),
          ...selectedCapabilities.reasoningEffortLevels.filter(
            (level) => level.value !== AUTO_EFFORT_VALUE,
          ),
        ]
      : [];
  const selectedEffort = effortLevels.find((level) => level.value === settings.defaultEffort);

  return (
    <>
      <SettingsRow
        title="Default model"
        description="Model every new chat starts with, so you do not pick it again. Last used keeps the model you chose most recently."
        resetAction={
          settings.defaultModel !== defaults.defaultModel ? (
            <SettingResetButton
              label="default model"
              onClick={() =>
                updateSettings({
                  defaultModel: defaults.defaultModel,
                  defaultEffort: defaults.defaultEffort,
                })
              }
            />
          ) : null
        }
        control={
          <SettingsSelectControl
            value={selectedOption?.slug ?? LAST_USED_MODEL_VALUE}
            onValueChange={(value) =>
              updateSettings({
                defaultModel: value,
                // Effort levels differ per model, and some models have none to choose from.
                defaultEffort:
                  value === LAST_USED_MODEL_VALUE ||
                  supportsAutoEffortRouting(provider, capabilitiesOf(value))
                    ? defaults.defaultEffort
                    : MODEL_DEFAULT_EFFORT_VALUE,
              })
            }
            ariaLabel="Default model"
            valueContent={selectedOption?.name ?? "Last used"}
          >
            <SelectItem hideIndicator value={LAST_USED_MODEL_VALUE}>
              Last used
            </SelectItem>
            {options.map((option) => (
              <SelectItem hideIndicator key={option.slug} value={option.slug}>
                {option.name}
              </SelectItem>
            ))}
          </SettingsSelectControl>
        }
      />
      {effortLevels.length > 0 ? (
        <SettingsRow
          title="Default effort"
          description="Reasoning effort every new chat starts with. Model default leaves it to the model."
          resetAction={
            settings.defaultEffort !== defaults.defaultEffort ? (
              <SettingResetButton
                label="default effort"
                onClick={() => updateSettings({ defaultEffort: defaults.defaultEffort })}
              />
            ) : null
          }
          control={
            <SettingsSelectControl
              value={selectedEffort?.value ?? MODEL_DEFAULT_EFFORT_VALUE}
              onValueChange={(value) => updateSettings({ defaultEffort: value })}
              ariaLabel="Default effort"
              valueContent={selectedEffort?.label ?? "Model default"}
            >
              <SelectItem hideIndicator value={MODEL_DEFAULT_EFFORT_VALUE}>
                Model default
              </SelectItem>
              {effortLevels.map((level) => (
                <SelectItem hideIndicator key={level.value} value={level.value}>
                  {level.label}
                </SelectItem>
              ))}
            </SettingsSelectControl>
          }
        />
      ) : null}
    </>
  );
}
