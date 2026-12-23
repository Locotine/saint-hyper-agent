import "../../index.css";

import type { ProviderKind, ProviderModelDescriptor } from "@saint/contracts";
import { useState } from "react";
import { page } from "vitest/browser";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { cleanup, render } from "vitest-browser-react";

const discovery = vi.hoisted(() => ({ models: [] as unknown[] }));

vi.mock("@tanstack/react-query", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tanstack/react-query")>()),
  useQuery: () => ({ data: { cwd: "/tmp" } }),
}));
// Only discovery is faked: the options are merged the way the real catalog hook does it.
vi.mock("~/hooks/useProviderModelCatalog", async () => {
  const { getAppModelOptions } = await import("~/appSettings");
  const { mergeDynamicModelOptions } = await import("~/providerModelOptions");
  return {
    useProviderModelCatalog: ({ selectedProvider }: { selectedProvider: ProviderKind }) => {
      const models = discovery.models as ProviderModelDescriptor[];
      const staticOptions = getAppModelOptions(selectedProvider, ["My Custom Model"]);
      return {
        modelOptionsByProvider: {
          [selectedProvider]:
            models.length > 0
              ? mergeDynamicModelOptions({
                  provider: selectedProvider,
                  staticOptions,
                  dynamicModels: models,
                })
              : staticOptions,
        },
        runtimeModelsByProvider: { [selectedProvider]: models },
      };
    },
  };
});

import { type AppSettings, AppSettingsSchema } from "~/appSettings";
import type { DefaultModelProvider } from "~/composerDraftModels";
import { DefaultModelSettingsRows } from "./DefaultModelSettingsRows";

const defaults = AppSettingsSchema.makeUnsafe({});
const update = vi.fn();

function Harness(props: { provider: DefaultModelProvider; initial: Partial<AppSettings> }) {
  const [settings, setSettings] = useState<AppSettings>({ ...defaults, ...props.initial });
  return (
    <DefaultModelSettingsRows
      provider={props.provider}
      settings={settings}
      defaults={defaults}
      updateSettings={(patch) => {
        update(patch);
        setSettings((current) => ({ ...current, ...patch }));
      }}
    />
  );
}

const optionNames = () =>
  page
    .getByRole("option")
    .elements()
    .map((option) => option.textContent?.trim());

beforeEach(() => {
  update.mockClear();
  discovery.models = [];
});
afterEach(cleanup);

it("lists the models and efforts Codex reports, not the built-in ones", async () => {
  discovery.models = [
    {
      slug: "gpt-99-nova",
      name: "GPT-99 Nova",
      supportedReasoningEfforts: [{ value: "low" }, { value: "high" }, { value: "persistent" }],
    },
    { slug: "gpt-99-mini", name: "GPT-99 Mini" },
  ];
  await render(<Harness provider="codex" initial={{ defaultModel: "__last-used" }} />);
  const picker = page.getByRole("combobox", { name: "Default model" });
  await picker.click();
  expect(optionNames()).toEqual(["Last used", "GPT-99 Nova", "GPT-99 Mini", "My Custom Model"]);

  await page.getByRole("option", { name: "GPT-99 Nova" }).click();
  expect(update).toHaveBeenLastCalledWith({ defaultModel: "gpt-99-nova", defaultEffort: "auto" });
  await page.getByRole("combobox", { name: "Default effort" }).click();
  expect(optionNames()).toEqual(["Model default", "Auto", "Low", "High", "Persistent"]);
  await page.getByRole("option", { name: "Persistent" }).click();

  await picker.click();
  await page.getByRole("option", { name: "GPT-99 Mini" }).click();
  expect(update).toHaveBeenLastCalledWith({
    defaultModel: "gpt-99-mini",
    defaultEffort: "__model-default",
  });
});

it("leaves out built-in Claude models the CLI does not report", async () => {
  discovery.models = [
    { slug: "default", resolvedModel: "claude-opus-5-5", name: "Default (recommended)" },
    { slug: "opus", resolvedModel: "claude-opus-5-5", name: "Opus 5.5" },
    { slug: "sonnet", resolvedModel: "claude-sonnet-99", name: "Sonnet 99" },
  ];
  await render(<Harness provider="claudeAgent" initial={{}} />);
  await page.getByRole("combobox", { name: "Default model" }).click();
  expect(optionNames()).toEqual([
    "Last used",
    "Claude Opus 5.5",
    "Claude Sonnet 99",
    "My Custom Model",
  ]);
});

it("keeps the saved model without falling back to the built-in list when nothing was fetched", async () => {
  await render(<Harness provider="codex" initial={{ defaultModel: "gpt-99-nova" }} />);
  const picker = page.getByRole("combobox", { name: "Default model" });
  await expect.element(picker).toHaveTextContent("GPT-99 Nova");
  await picker.click();
  expect(optionNames()).toEqual(["Last used", "GPT-99 Nova", "My Custom Model"]);
});
