import "../../index.css";

import { DEFAULT_SERVER_SETTINGS } from "@saint/contracts";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { page } from "vitest/browser";
import { expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

import { serverQueryKeys } from "~/lib/serverReactQuery";
import { ProviderUsageSettingsPanel } from "./ProviderUsageSettingsPanel";

const updateSettings = vi.hoisted(() => vi.fn());
const hidden = vi.hoisted(() => ({ providers: ["claudeAgent"], checks: true }));
vi.mock("~/appSettings", () => ({
  useAppSettings: () => ({
    settings: {
      disabledProviders: ["codex", ...hidden.providers],
      claudeUsageChecksEnabled: hidden.checks,
      railUsageProviders: ["codex", "claudeAgent"],
      railUsageInstanceIds: null,
      railUsageWindow: "both",
    },
    updateSettings,
  }),
}));

it("keeps disabled sidebar preferences when selecting another provider", async () => {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false, enabled: false } } });
  client.setQueryData(serverQueryKeys.settings(), DEFAULT_SERVER_SETTINGS);
  client.setQueryData(serverQueryKeys.allProviderUsage(), []);
  await render(
    <QueryClientProvider client={client}>
      <ProviderUsageSettingsPanel />
    </QueryClientProvider>,
  );
  await page
    .getByRole("switch", { name: "Show OpenCode usage at the bottom of the sidebar" })
    .click();
  expect(updateSettings).toHaveBeenCalledWith({
    railUsageInstanceIds: ["codex", "claudeAgent", "opencode"],
  });
});

it.each([true, false])("switches Claude usage checks from %s", async (checks) => {
  Object.assign(hidden, { providers: [], checks });
  const client = new QueryClient({ defaultOptions: { queries: { retry: false, enabled: false } } });
  client.setQueryData(serverQueryKeys.settings(), DEFAULT_SERVER_SETTINGS);
  client.setQueryData(serverQueryKeys.allProviderUsage(), [
    {
      provider: "claudeAgent",
      instanceId: "claudeAgent",
      updatedAt: "2026-12-28T00:00:00.000Z",
      limits: [],
      usageLines: [{ label: "Today", value: "7 tokens" }],
      status: "ok",
    },
  ]);
  const screen = await render(
    <QueryClientProvider client={client}>
      <ProviderUsageSettingsPanel />
    </QueryClientProvider>,
  );
  // A card left in the cache goes with the switch.
  expect(screen.container.textContent?.includes("7 tokens")).toBe(checks);
  await page.getByRole("switch", { name: "Check Claude usage" }).click();
  expect(updateSettings).toHaveBeenLastCalledWith({ claudeUsageChecksEnabled: !checks });
});
