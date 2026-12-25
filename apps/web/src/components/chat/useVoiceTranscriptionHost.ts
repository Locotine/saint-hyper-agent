// FILE: useVoiceTranscriptionHost.ts
// Purpose: The machine and Codex account that take a chat's voice notes: this computer when it has
//          a voice account, otherwise the chat's host.
// Layer: Chat composer hook
// Exports: useVoiceTranscriptionHost

import type { ProviderInstanceId, ProviderKind, ServerProviderStatus } from "@saint/contracts";
import type { HostId } from "@saint/shared/hostId";

import {
  getProviderInstanceOptions,
  useAppSettings,
  type ProviderInstanceOption,
} from "~/appSettings";
import { useProviderStatusesForLocalConfig } from "~/hooks/useProviderStatusesForLocalConfig";
import { useRefreshProviderStatusesNow } from "~/hooks/useProviderStatusRefresh";
import {
  resolveVoiceTranscriptionHost,
  resolveVoiceTranscriptionTarget,
} from "~/lib/providerAvailability";

export function useVoiceTranscriptionHost(input: {
  readonly chatHostId: HostId;
  /** What the chat's host reports. */
  readonly providerStatuses: readonly ServerProviderStatus[];
  readonly providerInstances: readonly ProviderInstanceOption[];
  readonly selectedProvider: ProviderKind;
  readonly selectedProviderInstanceId: ProviderInstanceId;
}) {
  const { settings } = useAppSettings();
  const localProviderStatuses = useProviderStatusesForLocalConfig();
  const { selectedProvider, selectedProviderInstanceId } = input;
  const voice = resolveVoiceTranscriptionHost({
    chatHostId: input.chatHostId,
    localTarget: resolveVoiceTranscriptionTarget({
      statuses: localProviderStatuses,
      providerInstances: getProviderInstanceOptions(settings),
      selectedProvider,
      selectedProviderInstanceId,
    }),
    chatHostTarget: resolveVoiceTranscriptionTarget({
      statuses: input.providerStatuses,
      providerInstances: input.providerInstances,
      selectedProvider,
      selectedProviderInstanceId,
    }),
  });
  return { ...voice, refreshStatus: useRefreshProviderStatusesNow(voice.hostId) };
}
