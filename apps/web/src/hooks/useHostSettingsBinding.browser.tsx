// FILE: useHostSettingsBinding.browser.tsx
// Purpose: Provider settings opened for a connected host are read from and saved on that host.
// Layer: Vitest browser tests

import { DEFAULT_SERVER_SETTINGS, type ServerSettingsView } from "@saint/contracts";
import { sshHostId } from "@saint/shared/hostId";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import type { ReactNode } from "react";
import { beforeEach, expect, it, vi } from "vitest";
import { renderHook } from "vitest-browser-react";

const fixture = vi.hoisted(() => ({
  hosts: new Set<string>(),
  getSettings: vi.fn(),
  updateSettings: vi.fn(),
  refreshProviders: vi.fn(),
}));
vi.mock("~/hosts/hostApi", () => ({
  apiFor: (hostId: string) => {
    fixture.hosts.add(hostId);
    return {
      server: {
        getSettings: fixture.getSettings,
        updateSettings: fixture.updateSettings,
        refreshProviders: fixture.refreshProviders,
      },
    };
  },
}));

import { useHostSettingsBinding } from "./useHostSettingsBinding";

const HOST = sshHostId("a1b2c3d4");
const settings = {
  ...DEFAULT_SERVER_SETTINGS,
  providerInstances: {},
} as unknown as ServerSettingsView;

const mount = () => {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return renderHook(() => useHostSettingsBinding(HOST), {
    wrapper: ({ children }: { children: ReactNode }) => (
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    ),
  });
};

beforeEach(() => {
  vi.clearAllMocks();
  fixture.hosts.clear();
  localStorage.clear();
  fixture.getSettings.mockResolvedValue(settings);
  fixture.refreshProviders.mockResolvedValue({ providers: [] });
});

it("saves a changed provider path on the host and leaves this computer's settings alone", async () => {
  fixture.updateSettings.mockImplementation(async () => ({
    ...settings,
    providers: {
      ...settings.providers,
      codex: { ...settings.providers.codex, binaryPath: "/opt/codex" },
    },
  }));
  const hook = await mount();
  await vi.waitFor(() => expect(hook.result.current.binding).not.toBeNull());
  await hook.act(() =>
    hook.result.current.binding!.updateSettingsAndWait({ codexBinaryPath: "/opt/codex" }),
  );
  expect(fixture.updateSettings).toHaveBeenCalledTimes(1);
  expect(JSON.stringify(fixture.updateSettings.mock.calls[0]![0])).toContain("/opt/codex");
  expect([...fixture.hosts]).toEqual([HOST]);
  expect(hook.result.current.binding!.settings.codexBinaryPath).toBe("/opt/codex");
  expect(localStorage.getItem("saint:app-settings:v1")).toBeNull();
  await hook.unmount();
});

it("goes back to what the host has when it refuses a change", async () => {
  fixture.updateSettings.mockRejectedValue(new Error("not allowed"));
  const hook = await mount();
  await vi.waitFor(() => expect(hook.result.current.binding).not.toBeNull());
  const before = hook.result.current.binding!.settings.codexBinaryPath;
  await hook.act(() =>
    hook.result.current.binding!.updateSettingsAndWait({ codexBinaryPath: "/opt/codex" }),
  );
  await vi.waitFor(() =>
    expect(hook.result.current.binding!.settings.codexBinaryPath).toBe(before),
  );
  await hook.unmount();
});
