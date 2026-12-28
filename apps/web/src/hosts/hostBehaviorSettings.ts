// FILE: hostBehaviorSettings.ts
// Purpose: Settings of this computer that a host's own server acts on. Settings are saved on the
//          local server only, so a connected host is told about them.
// Layer: Web host connections
// Exports: hostBehaviorSettings, pushHostBehaviorSettings

import type { NativeApi, ServerSettingsView } from "@saint/contracts";

export type HostBehaviorSettings = Pick<
  ServerSettingsView,
  "backgroundCompactionEnabled" | "idleCompactionEnabled" | "claudeUsageChecksEnabled"
>;

export function hostBehaviorSettings(settings: ServerSettingsView): HostBehaviorSettings {
  return {
    backgroundCompactionEnabled: settings.backgroundCompactionEnabled,
    idleCompactionEnabled: settings.idleCompactionEnabled,
    claudeUsageChecksEnabled: settings.claudeUsageChecksEnabled,
  };
}

/** Writes to the host only what differs there. */
export async function pushHostBehaviorSettings(
  api: Pick<NativeApi, "server">,
  wanted: HostBehaviorSettings,
): Promise<void> {
  const current = hostBehaviorSettings(await api.server.getSettings());
  const same =
    current.backgroundCompactionEnabled === wanted.backgroundCompactionEnabled &&
    current.idleCompactionEnabled === wanted.idleCompactionEnabled &&
    current.claudeUsageChecksEnabled === wanted.claudeUsageChecksEnabled;
  if (!same) await api.server.updateSettings(wanted);
}
