import { DEFAULT_SERVER_SETTINGS_VIEW, type NativeApi } from "@saint/contracts";
import { describe, expect, it, vi } from "vitest";

import { hostBehaviorSettings, pushHostBehaviorSettings } from "./hostBehaviorSettings";

describe("pushHostBehaviorSettings", () => {
  const host = (saved: object) => {
    const updateSettings = vi.fn(async (_patch: object) => DEFAULT_SERVER_SETTINGS_VIEW);
    const getSettings = async () => ({ ...DEFAULT_SERVER_SETTINGS_VIEW, ...saved });
    const api = { server: { getSettings, updateSettings } } as unknown as Pick<NativeApi, "server">;
    return { api, updateSettings };
  };

  it("tells a host what it does differently, and nothing else of this computer", async () => {
    const wanted = hostBehaviorSettings({
      ...DEFAULT_SERVER_SETTINGS_VIEW,
      idleCompactionEnabled: true,
    });
    const { api, updateSettings } = host({});
    await pushHostBehaviorSettings(api, wanted);
    expect(updateSettings).toHaveBeenCalledExactlyOnceWith({ idleCompactionEnabled: true });
  });

  it("passes on every setting the host's server acts on, and no path or account", async () => {
    const claudeAgent = {
      ...DEFAULT_SERVER_SETTINGS_VIEW.providers.claudeAgent,
      confirmColdCacheResume: false,
      binaryPath: "/home/me/bin/claude",
    };
    const wanted = hostBehaviorSettings({
      ...DEFAULT_SERVER_SETTINGS_VIEW,
      sidechatExpiry: "never",
      sourceControlCustomInstructions: "Write in Vietnamese",
      addProjectBaseDirectory: "/home/me/code",
      providers: { ...DEFAULT_SERVER_SETTINGS_VIEW.providers, claudeAgent },
      skills: { disabled: ["deploy"] },
    });
    const { api, updateSettings } = host({});
    await pushHostBehaviorSettings(api, wanted);
    expect(updateSettings.mock.calls).toEqual([
      [
        {
          sidechatExpiry: "never",
          sourceControlCustomInstructions: "Write in Vietnamese",
          skills: { disabled: ["deploy"] },
        },
      ],
      [{ providers: { claudeAgent: { confirmColdCacheResume: false } } }],
    ]);
  });

  it("leaves out a setting an older host does not know", async () => {
    const { api, updateSettings } = host({ sidechatExpiry: undefined });
    const wanted = hostBehaviorSettings({ ...DEFAULT_SERVER_SETTINGS_VIEW, sidechatExpiry: "24h" });
    await pushHostBehaviorSettings(api, wanted);
    expect(updateSettings).not.toHaveBeenCalled();
  });

  it("switches Claude usage checks off there too", async () => {
    const { api, updateSettings } = host({});
    const off = { ...DEFAULT_SERVER_SETTINGS_VIEW, claudeUsageChecksEnabled: false };
    await pushHostBehaviorSettings(api, hostBehaviorSettings(off));
    expect(updateSettings).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ claudeUsageChecksEnabled: false }),
    );
  });

  it("leaves a host alone that agrees", async () => {
    const { api, updateSettings } = host({ idleCompactionEnabled: true });
    const wanted = { ...DEFAULT_SERVER_SETTINGS_VIEW, idleCompactionEnabled: true };
    await pushHostBehaviorSettings(api, hostBehaviorSettings(wanted));
    expect(updateSettings).not.toHaveBeenCalled();
  });
});
