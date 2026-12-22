import { describe, expect, it } from "vitest";

import {
  isSettingsSectionAvailable,
  normalizeSettingsSection,
  SETTINGS_NAV_ITEMS,
  SETTINGS_SECTION_IDS,
} from "./settingsNavigation";

describe("settings sections", () => {
  it("lists every section a browser can open once", () => {
    expect(isSettingsSectionAvailable("connectors")).toBe(true);
    const ids = SETTINGS_NAV_ITEMS.map((item) => item.id);
    expect(new Set(ids).size).toBe(ids.length);
    // Remote hosts and Updates also need the desktop bridge, which tests do not have.
    expect(ids.toSorted()).toEqual(
      SETTINGS_SECTION_IDS.filter((id) => id !== "remote-hosts" && id !== "updates").toSorted(),
    );
    expect(normalizeSettingsSection("connectors")).toBe("connectors");
  });

  it("shows Remote hosts only in desktop windows that expose the bridge", () => {
    expect(isSettingsSectionAvailable("remote-hosts", () => true)).toBe(true);
    expect(isSettingsSectionAvailable("remote-hosts", () => false)).toBe(false);
    expect(normalizeSettingsSection("remote-hosts")).toBe("general");
  });

  it("shows Updates only in desktop windows that expose the updater bridge", () => {
    expect(
      isSettingsSectionAvailable(
        "updates",
        () => true,
        () => true,
      ),
    ).toBe(true);
    expect(
      isSettingsSectionAvailable(
        "updates",
        () => true,
        () => false,
      ),
    ).toBe(false);
    expect(normalizeSettingsSection("updates")).toBe("general");
  });

  it("falls back to General for unknown sections", () => {
    expect(normalizeSettingsSection("nope")).toBe("general");
    expect(normalizeSettingsSection(undefined)).toBe("general");
  });
});
