import {
  AUTO_EFFORT_VALUE,
  type ProviderKind,
  type ProviderModelDescriptor,
} from "@saint/contracts";
import {
  getModelCapabilities,
  hasEffortLevel,
  supportsAutoEffortRouting,
  trimOrNull,
} from "@saint/shared/model";

export type CodexReasoningEffortSupport = "supported" | "unsupported" | "unknown";

// Runtime discovery is authoritative when present. Before it arrives, known static
// models can still validate built-in efforts; genuinely unknown models remain open
// to forward-compatible runtime-only values.
export function classifyProviderReasoningEffortSupport(input: {
  provider: ProviderKind;
  model: string | null | undefined;
  effort: string | null | undefined;
  runtimeModel?: ProviderModelDescriptor | undefined;
}): CodexReasoningEffortSupport {
  const effort = trimOrNull(input.effort);
  if (!effort) {
    return "unsupported";
  }

  const runtimeEfforts = input.runtimeModel?.supportedReasoningEfforts;
  const staticCapabilities = getModelCapabilities(input.provider, input.model);
  if (runtimeEfforts && runtimeEfforts.length > 0) {
    if (effort === AUTO_EFFORT_VALUE) {
      const runtimeCaps = {
        ...staticCapabilities,
        reasoningEffortLevels: runtimeEfforts.map((candidate) => ({
          value: candidate.value,
          label: candidate.label ?? candidate.value,
        })),
      };
      return supportsAutoEffortRouting(input.provider, runtimeCaps) ? "supported" : "unsupported";
    }
    return runtimeEfforts.some((candidate) => candidate.value === effort)
      ? "supported"
      : "unsupported";
  }

  if (effort === AUTO_EFFORT_VALUE) {
    return supportsAutoEffortRouting(input.provider, staticCapabilities)
      ? "supported"
      : "unsupported";
  }

  if (staticCapabilities.reasoningEffortLevels.length === 0) {
    return "unknown";
  }
  return hasEffortLevel(staticCapabilities, effort) ? "supported" : "unsupported";
}

export function classifyCodexReasoningEffortSupport(
  input: Omit<Parameters<typeof classifyProviderReasoningEffortSupport>[0], "provider">,
): CodexReasoningEffortSupport {
  return classifyProviderReasoningEffortSupport({ ...input, provider: "codex" });
}
