// FILE: UpdatesSettingsPanel.browser.tsx
// Purpose: Lock the desktop-only Updates panel copy and entry points.
// Layer: Browser UI test

import "../../index.css";

import type { DesktopUpdateState } from "@saint/contracts";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

const harness = vi.hoisted(() => ({
  openExternalLink: vi.fn(),
  persistAppStateNow: vi.fn(),
  toastAdd: vi.fn(),
}));

vi.mock("~/env", () => ({ isElectron: true }));

vi.mock("~/lib/linkChips", () => ({ openExternalLink: harness.openExternalLink }));

vi.mock("~/store", () => ({
  createHostStore: vi.fn(),
  HostStoreProvider: ({ children }: { children: unknown }) => children,
  useStore: Object.assign((selector: (store: Record<string, unknown>) => unknown) => selector({}), {
    getState: () => ({}),
    subscribe: () => () => {},
  }),
  persistAppStateNow: harness.persistAppStateNow,
}));

vi.mock("~/components/ui/toast", () => ({
  toastManager: { add: harness.toastAdd },
}));

import { UpdatesSettingsPanel } from "./DesktopSettingsPanels";

const RELEASES_URL = "https://github.com/Locotine/saint-hyper-agent/releases";

const IDLE_STATE: DesktopUpdateState = {
  enabled: true,
  status: "idle",
  currentVersion: "1.2.3",
  hostArch: "arm64",
  appArch: "arm64",
  runningUnderArm64Translation: false,
  availableVersion: null,
  downloadedVersion: null,
  downloadPercent: null,
  checkedAt: null,
  message: null,
  errorContext: null,
  canRetry: false,
  installFailureCount: 0,
  flavor: "production",
  releaseUrl: RELEASES_URL,
};

function setDesktopBridge(value: unknown): void {
  Object.defineProperty(window, "desktopBridge", {
    configurable: true,
    value,
  });
}

function updaterBridge(initial: DesktopUpdateState) {
  const listenerRef: { current: ((state: DesktopUpdateState) => void) | null } = {
    current: null,
  };
  const unsubscribe = vi.fn();
  const bridge = {
    getUpdateState: vi.fn().mockResolvedValue(initial),
    checkForUpdates: vi.fn().mockResolvedValue({ ...initial, status: "up-to-date" }),
    downloadUpdate: vi.fn(),
    installUpdate: vi.fn(),
    onUpdateState: vi.fn((listener: (state: DesktopUpdateState) => void) => {
      listenerRef.current = listener;
      return unsubscribe;
    }),
  };
  return { bridge, listenerRef, unsubscribe };
}

beforeEach(() => {
  harness.openExternalLink.mockReset();
  harness.persistAppStateNow.mockReset();
  harness.toastAdd.mockReset();
  setDesktopBridge(undefined);
});

afterEach(() => {
  document.body.innerHTML = "";
  setDesktopBridge(undefined);
});

describe("UpdatesSettingsPanel", () => {
  it("shows the version, checks for updates, installs, and links to all releases", async () => {
    const { bridge, listenerRef, unsubscribe } = updaterBridge(IDLE_STATE);
    const downloaded: DesktopUpdateState = {
      ...IDLE_STATE,
      status: "downloaded",
      availableVersion: "1.2.4",
      downloadedVersion: "1.2.4",
    };
    bridge.installUpdate.mockResolvedValue({ accepted: true, completed: false, state: downloaded });
    setDesktopBridge(bridge);

    const mounted = await render(<UpdatesSettingsPanel active />);
    await expect.element(mounted.getByText("1.2.3")).toBeVisible();
    await expect.element(mounted.getByText("Not checked yet.")).toBeVisible();

    await mounted.getByRole("button", { name: "Check for updates" }).click();
    await expect
      .element(mounted.getByText("You're up to date on 1.2.3. Click to check again."))
      .toBeVisible();
    expect(bridge.checkForUpdates).toHaveBeenCalledOnce();

    listenerRef.current?.(downloaded);
    await expect
      .element(mounted.getByText("Update 1.2.4 is ready. Click to restart and install."))
      .toBeVisible();
    await mounted.getByRole("button", { name: "Restart to update" }).click();
    await vi.waitFor(() => {
      expect(harness.persistAppStateNow).toHaveBeenCalledOnce();
      expect(bridge.installUpdate).toHaveBeenCalledOnce();
    });
    await expect.element(mounted.getByRole("button", { name: "Restarting…" })).toBeDisabled();

    await mounted.getByRole("button", { name: "All releases" }).click();
    expect(harness.openExternalLink).toHaveBeenCalledWith(RELEASES_URL);

    await mounted.unmount();
    expect(unsubscribe).toHaveBeenCalledOnce();
  });

  it("disables the check when automatic updates are off", async () => {
    const { bridge } = updaterBridge({ ...IDLE_STATE, enabled: false, status: "disabled" });
    setDesktopBridge(bridge);

    const mounted = await render(<UpdatesSettingsPanel active />);
    await expect
      .element(mounted.getByText("Automatic updates are not available right now."))
      .toBeVisible();
    await expect.element(mounted.getByRole("button", { name: "Check for updates" })).toBeDisabled();
    await mounted.unmount();
  });

  it("renders nothing without the desktop updater bridge", async () => {
    const mounted = await render(<UpdatesSettingsPanel active />);
    expect(mounted.container.textContent).toBe("");
    await mounted.unmount();
  });
});
