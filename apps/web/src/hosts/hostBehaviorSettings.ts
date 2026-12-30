// FILE: hostBehaviorSettings.ts
// Purpose: Settings of this computer that a host's own server acts on. Settings are saved on the
//          local server only, so a connected host is told about them.
// Layer: Web host connections
// Exports: hostBehaviorSettings, pushHostBehaviorSettings

import type { NativeApi, ServerSettingsPatch, ServerSettingsView } from "@saint/contracts";

const HOST_BEHAVIOR_KEYS = [
  "backgroundCompactionEnabled",
  "idleCompactionEnabled",
  "claudeUsageChecksEnabled",
  "lowerProviderProcessPriority",
  "githubInboxIncludeUpstreams",
  "sidechatExpiry",
  "sourceControlWritingStyle",
  "sourceControlCustomInstructions",
] as const satisfies readonly (keyof ServerSettingsView)[];
const HOST_CLAUDE_KEYS = ["confirmColdCacheResume", "enableArtifacts"] as const;

/** What the host is told: no path, account, secret or other fact of this computer. */
export type HostBehaviorSettings = Pick<ServerSettingsView, (typeof HOST_BEHAVIOR_KEYS)[number]> & {
  readonly claudeAgent: Pick<
    ServerSettingsView["providers"]["claudeAgent"],
    (typeof HOST_CLAUDE_KEYS)[number]
  >;
  readonly disabledSkills: ServerSettingsView["skills"]["disabled"];
};

function pick<T extends object, K extends keyof T>(from: T, keys: readonly K[]): Pick<T, K> {
  return Object.fromEntries(keys.map((key) => [key, from[key]])) as Pick<T, K>;
}

/** The wanted values that differ; a setting an older host does not know is left out. */
function changed<T extends object>(current: T, wanted: T): Partial<T> {
  return Object.fromEntries(
    Object.entries(wanted).filter(([key, value]) => {
      const now = current[key as keyof T];
      return now !== undefined && now !== value;
    }),
  ) as Partial<T>;
}

export function hostBehaviorSettings(settings: ServerSettingsView): HostBehaviorSettings {
  return {
    ...pick(settings, HOST_BEHAVIOR_KEYS),
    claudeAgent: pick(settings.providers.claudeAgent, HOST_CLAUDE_KEYS),
    disabledSkills: settings.skills.disabled,
  };
}

/** Writes to the host only what differs there. */
export async function pushHostBehaviorSettings(
  api: Pick<NativeApi, "server">,
  wanted: HostBehaviorSettings,
): Promise<void> {
  const settings = await api.server.getSettings();
  const sameSkills =
    settings.skills.disabled.toSorted().join("\n") === wanted.disabledSkills.toSorted().join("\n");
  const patch: ServerSettingsPatch = {
    ...changed(pick(settings, HOST_BEHAVIOR_KEYS), pick(wanted, HOST_BEHAVIOR_KEYS)),
    ...(sameSkills ? {} : { skills: { disabled: wanted.disabledSkills } }),
  };
  if (Object.keys(patch).length > 0) await api.server.updateSettings(patch);

  // On its own, so that a host that refuses one of these has the rest by then.
  const claudeAgent = changed(
    pick(settings.providers.claudeAgent, HOST_CLAUDE_KEYS),
    wanted.claudeAgent,
  );
  if (Object.keys(claudeAgent).length > 0) {
    await api.server.updateSettings({ providers: { claudeAgent } });
  }
}
