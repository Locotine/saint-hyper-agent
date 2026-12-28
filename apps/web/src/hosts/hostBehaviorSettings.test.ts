import { DEFAULT_SERVER_SETTINGS_VIEW, type NativeApi } from "@saint/contracts";
import { describe, expect, it, vi } from "vitest";

import { hostBehaviorSettings, pushHostBehaviorSettings } from "./hostBehaviorSettings";

describe("pushHostBehaviorSettings", () => {
  const host = (saved: object) => {
    const updateSettings = vi.fn(async () => DEFAULT_SERVER_SETTINGS_VIEW);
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
    expect(updateSettings).toHaveBeenCalledExactlyOnceWith({
      backgroundCompactionEnabled: false,
      idleCompactionEnabled: true,
      claudeUsageChecksEnabled: true,
    });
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
    await pushHostBehaviorSettings(api, {
      backgroundCompactionEnabled: false,
      idleCompactionEnabled: true,
      claudeUsageChecksEnabled: true,
    });
    expect(updateSettings).not.toHaveBeenCalled();
  });
});
