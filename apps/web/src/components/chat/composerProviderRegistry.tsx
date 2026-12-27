// FILE: composerProviderRegistry.tsx
// Purpose: Normalizes provider-specific composer state for display and dispatch.
// Layer: Chat composer orchestration
// Depends on: shared model helpers and runtime model discovery metadata.

import {
  AUTO_EFFORT_VALUE,
  type ModelCapabilities,
  type ModelSlug,
  type ProviderKind,
  type ProviderModelDescriptor,
  type ProviderModelOptions,
} from "@saint/contracts";
import {
  getDefaultContextWindow,
  getDefaultEffort,
  hasEffortLevel,
  isClaudeUltrathinkPrompt,
  normalizeAntigravityModelOptions,
  normalizeClaudeModelOptions,
  normalizeOpenCodeModelOptions,
  resolveLabeledOptionValue,
  supportsAutoEffortRouting,
  trimOrNull,
} from "@saint/shared/model";
import { classifyCodexReasoningEffortSupport } from "../../lib/codexReasoningEffort";
import { getRuntimeAwareModelCapabilities } from "./runtimeModelCapabilities";

export type ComposerProviderStateInput = {
  provider: ProviderKind;
  model: ModelSlug;
  runtimeModel?: ProviderModelDescriptor | undefined;
  prompt: string;
  modelOptions: ProviderModelOptions | null | undefined;
};

export type ComposerProviderState = {
  provider: ProviderKind;
  promptEffort: string | null;
  modelOptionsForDispatch: ProviderModelOptions[ProviderKind] | undefined;
  composerFrameClassName?: string;
  composerSurfaceClassName?: string;
  modelPickerIconClassName?: string;
};

/** The chosen window, unless it is the model's own or was kept from a model with other sizes. */
function contextWindowForDispatch(
  caps: ModelCapabilities,
  selected: string | null | undefined,
): { contextWindow?: string } {
  const contextWindow = trimOrNull(selected);
  const known = caps.contextWindowOptions;
  const fits = known.length === 0 || known.some((option) => option.value === contextWindow);
  return contextWindow && fits && contextWindow !== getDefaultContextWindow(caps)
    ? { contextWindow }
    : {};
}

export function getComposerProviderState(input: ComposerProviderStateInput): ComposerProviderState {
  const { provider, model, runtimeModel, prompt, modelOptions } = input;
  const caps = getRuntimeAwareModelCapabilities({ provider, model, runtimeModel });

  let rawEffort: string | null = null;
  let normalizedOptions: ProviderModelOptions[ProviderKind] | undefined;

  switch (provider) {
    case "codex": {
      const providerOptions = modelOptions?.codex;
      rawEffort = trimOrNull(providerOptions?.reasoningEffort);
      const defaultReasoningEffort = getDefaultEffort(caps);
      const reasoningEffortSupport = classifyCodexReasoningEffortSupport({
        model,
        effort: rawEffort,
        ...(runtimeModel ? { runtimeModel } : {}),
      });
      const isAutoEffort =
        rawEffort === AUTO_EFFORT_VALUE && supportsAutoEffortRouting("codex", caps);
      const reasoningEffort =
        rawEffort &&
        (isAutoEffort || reasoningEffortSupport !== "unsupported") &&
        rawEffort !== defaultReasoningEffort
          ? rawEffort
          : undefined;
      const fastModeEnabled = caps.supportsFastMode && providerOptions?.fastMode === true;
      const nextOptions = {
        ...(reasoningEffort ? { reasoningEffort } : {}),
        ...(fastModeEnabled || providerOptions?.fastMode === false
          ? { fastMode: fastModeEnabled }
          : {}),
        ...contextWindowForDispatch(caps, providerOptions?.contextWindow),
      };
      normalizedOptions = Object.keys(nextOptions).length > 0 ? nextOptions : undefined;
      break;
    }
    case "claudeAgent": {
      const providerOptions = modelOptions?.claudeAgent;
      rawEffort = trimOrNull(providerOptions?.effort);
      normalizedOptions = normalizeClaudeModelOptions(model, providerOptions, caps);
      break;
    }
    case "antigravity": {
      const providerOptions = modelOptions?.antigravity;
      rawEffort = trimOrNull(providerOptions?.reasoningEffort);
      normalizedOptions = normalizeAntigravityModelOptions(model, providerOptions, caps);
      break;
    }
    case "opencode": {
      const providerOptions = modelOptions?.opencode;
      rawEffort = trimOrNull(providerOptions?.variant);
      const variantOptions = caps.variantOptions ?? [];
      const reasoningVariant =
        rawEffort && variantOptions.some((option) => option.value === rawEffort)
          ? rawEffort
          : undefined;
      const agent = trimOrNull(providerOptions?.agent);
      if (variantOptions.length > 0) {
        const nextOptions = {
          ...(reasoningVariant ? { variant: reasoningVariant } : {}),
          ...(agent ? { agent } : {}),
          ...contextWindowForDispatch(caps, providerOptions?.contextWindow),
        };
        normalizedOptions = Object.keys(nextOptions).length > 0 ? nextOptions : undefined;
        break;
      }
      normalizedOptions = normalizeOpenCodeModelOptions(providerOptions);
      break;
    }
  }

  const draftEffort = trimOrNull(rawEffort);

  const isPromptInjected = draftEffort
    ? caps.promptInjectedEffortLevels.includes(draftEffort)
    : false;
  const isAutoDraftEffort =
    draftEffort === AUTO_EFFORT_VALUE && supportsAutoEffortRouting(provider, caps);
  const promptEffort =
    provider === "opencode"
      ? resolveLabeledOptionValue(caps.variantOptions, draftEffort)
      : draftEffort &&
          !isPromptInjected &&
          (isAutoDraftEffort ||
            (provider === "codex"
              ? classifyCodexReasoningEffortSupport({
                  model,
                  effort: draftEffort,
                  ...(runtimeModel ? { runtimeModel } : {}),
                }) !== "unsupported"
              : hasEffortLevel(caps, draftEffort)))
        ? draftEffort
        : null;

  const ultrathinkActive =
    caps.promptInjectedEffortLevels.length > 0 && isClaudeUltrathinkPrompt(prompt);

  return {
    provider,
    promptEffort,
    modelOptionsForDispatch: normalizedOptions,
    ...(ultrathinkActive ? { composerFrameClassName: "ultrathink-frame" } : {}),
    ...(ultrathinkActive ? { modelPickerIconClassName: "ultrathink-chroma" } : {}),
  };
}
