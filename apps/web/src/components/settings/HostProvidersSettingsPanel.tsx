// FILE: HostProvidersSettingsPanel.tsx
// Purpose: Settings → Providers for the connected host it renders for: the accounts, tools and
//          switches of that host's own server.
// Layer: Settings panel
// Exports: HostProvidersSettingsPanel

import type { ProviderKind } from "@saint/contracts";

import { useHostSettingsBinding } from "~/hooks/useHostSettingsBinding";
import { useHostId } from "~/hosts/hostScope";
import { ProvidersSettingsPanel } from "./ProvidersSettingsPanel";
import { SettingsEmptyState } from "./SettingsPanelPrimitives";

export function HostProvidersSettingsPanel(props: { providerTarget: ProviderKind | null }) {
  const { binding, error } = useHostSettingsBinding(useHostId());
  if (!binding) {
    return (
      <SettingsEmptyState layout="status" {...(error ? { tone: "destructive" as const } : {})}>
        {error ? error.message : "Loading the host's settings…"}
      </SettingsEmptyState>
    );
  }
  return (
    <ProvidersSettingsPanel
      {...binding}
      active
      providerTarget={props.providerTarget}
      resetEpoch={0}
    />
  );
}
