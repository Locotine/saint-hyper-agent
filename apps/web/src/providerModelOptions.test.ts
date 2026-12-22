// FILE: providerModelOptions.test.ts
// Purpose: Verifies provider-aware model-name formatting for picker and composer labels.
// Layer: Web unit tests
// Depends on: providerModelOptions shared formatting helpers.

import { MODEL_OPTIONS_BY_PROVIDER } from "@saint/contracts";
import { describe, expect, it } from "vitest";
import { getAppModelOptions } from "./appSettings";

import {
  buildModelSelection,
  buildNextProviderOptions,
  formatProviderModelOptionName,
  groupProviderModelOptionsWithFavorites,
  mergeDynamicModelOptions,
  providerModelOptionProvenanceLabel,
  resolveModelGroupDefaultOpen,
  shouldUseCollapsibleModelGroups,
  type ProviderModelOption,
} from "./providerModelOptions";

describe("Antigravity model options", () => {
  it("keeps the base model and effort as separate selection fields", () => {
    const options = buildNextProviderOptions("antigravity", undefined, {
      reasoningEffort: "high",
    });

    expect(options).toEqual({ reasoningEffort: "high" });
    expect(buildModelSelection("antigravity", "Gemini 3.5 Flash", options)).toEqual({
      provider: "antigravity",
      model: "Gemini 3.5 Flash",
      options: { reasoningEffort: "high" },
    });
  });
});

describe("Claude model selections", () => {
  it("preserves the discovered Auto capability with the selected model", () => {
    expect(buildModelSelection("claudeAgent", "claude-haiku-4-5", undefined, false)).toEqual({
      provider: "claudeAgent",
      model: "claude-haiku-4-5",
      supportsAutoMode: false,
    });
  });
});

describe("formatProviderModelOptionName", () => {
  it("humanizes unknown OpenCode runtime model slugs using the model identifier", () => {
    expect(
      formatProviderModelOptionName({
        provider: "opencode",
        slug: "opencode-go/kimi-k2.6",
      }),
    ).toBe("Kimi K2.6");
  });

  it("preserves nested OpenCode provider slugs from OmniRoute", () => {
    const options = mergeDynamicModelOptions({
      provider: "opencode",
      staticOptions: [],
      dynamicModels: [
        {
          slug: "omniroute/antigravity/gemini-3.7-flash-high",
          name: "Gemini 3.7 Flash High",
        },
      ],
    });

    expect(options).toEqual([
      {
        slug: "omniroute/antigravity/gemini-3.7-flash-high",
        name: "Gemini 3.7 Flash High",
      },
    ]);
  });

  it("keeps known OpenCode-backed models on their shared display names", () => {
    expect(
      formatProviderModelOptionName({
        provider: "opencode",
        slug: "openai/gpt-5",
      }),
    ).toBe("GPT-5");
  });

  it("leaves non-OpenCode unknown slugs unchanged", () => {
    expect(
      formatProviderModelOptionName({
        provider: "codex",
        slug: "custom/internal-model",
      }),
    ).toBe("custom/internal-model");
  });
});

describe("mergeDynamicModelOptions", () => {
  it.each(["opencode"] as const)(
    "preserves %s discovery names when selection adds a placeholder",
    (provider) => {
      const dynamicModels = [
        { slug: "zai/glm-5.3-flash", name: "GLM-5.3-Flash", expected: "GLM 5.3 Flash" },
        {
          slug: "anthropic/claude-opus-4-9-20260715",
          name: "claude-opus-4-9-20260715",
          expected: "Claude Opus 4.9 20260715",
        },
        { slug: "zai/glm-5.3-fast", name: "GLM-5.3 Highspeed", expected: "GLM 5.3 Highspeed" },
        {
          slug: "deepseek/deepseek-v4-flash",
          name: "DeepSeek V4 Flash",
          expected: "DeepSeek V4 Flash",
        },
        {
          slug: "opencode/minimax-m2.5-free",
          name: "MiniMax M2.5 Free",
          expected: "MiniMax M2.5 Free",
        },
        { slug: "kimi-for-coding/k2p6", name: "K2P6", expected: "K2P6" },
        { slug: "custom/MyModel", name: "MyModel", expected: "MyModel" },
      ];
      for (const model of dynamicModels) {
        for (const selected of [undefined, model.slug]) {
          const options = mergeDynamicModelOptions({
            provider,
            staticOptions: getAppModelOptions(provider, [], selected),
            dynamicModels,
          });
          expect(options.find((option) => option.slug === model.slug)?.name).toBe(model.expected);
        }
      }
    },
  );

  it("uses the live Antigravity catalog as authoritative and includes newly discovered models", () => {
    expect(
      mergeDynamicModelOptions({
        provider: "antigravity",
        staticOptions: [
          { slug: "Gemini 3.5 Flash", name: "Gemini 3.5 Flash" },
          { slug: "Claude Sonnet 4.6", name: "Claude Sonnet 4.6" },
          { slug: "custom/private-model", name: "custom/private-model", isCustom: true },
        ],
        dynamicModels: [
          { slug: "Gemini 4 Pro", name: "Gemini 4 Pro" },
          { slug: "Claude Sonnet 5", name: "Claude Sonnet 5" },
        ],
      }),
    ).toEqual([
      { slug: "Gemini 4 Pro", name: "Gemini 4 Pro" },
      { slug: "Claude Sonnet 5", name: "Claude Sonnet 5" },
      { slug: "custom/private-model", name: "custom/private-model", isCustom: true },
    ]);
  });

  it("preserves runtime descriptions without inventing them for custom models", () => {
    const options = mergeDynamicModelOptions({
      provider: "opencode",
      staticOptions: [{ slug: "custom:model", name: "Custom model", isCustom: true }],
      dynamicModels: [
        {
          slug: "gpt-5.6-luna",
          name: "GPT-5.6 Luna",
          description: " 0.4x Factory token rate ",
        },
        { slug: "custom:model", name: "Custom model" },
      ],
    });

    expect(options).toEqual([
      {
        slug: "gpt-5.6-luna",
        name: "GPT-5.6 Luna",
        description: "0.4x Factory token rate",
      },
      { slug: "custom:model", name: "Custom model" },
    ]);
  });

  it("orders discovered Claude models by the curated catalog, not by CLI order", () => {
    expect(
      mergeDynamicModelOptions({
        provider: "claudeAgent",
        staticOptions: [
          { slug: "claude-fable-5", name: "Claude Fable 5" },
          { slug: "claude-opus-5", name: "Claude Opus 5" },
          { slug: "claude-sonnet-5", name: "Claude Sonnet 5" },
          { slug: "claude-sonnet-4-6", name: "Claude Sonnet 4.6" },
          { slug: "claude-haiku-4-5", name: "Claude Haiku 4.5" },
        ],
        dynamicModels: [
          { slug: "default", name: "Default (recommended)" },
          { slug: "claude-haiku-4-5", name: "Claude Haiku 4.5" },
          { slug: "claude-sonnet-5", name: "Claude Sonnet 5" },
          { slug: "claude-fable-5", name: "Claude Fable 5" },
          { slug: "claude-opus-5", name: "Claude Opus 5" },
        ],
      }).map((option) => option.slug),
    ).toEqual([
      "claude-fable-5",
      "claude-opus-5",
      "claude-sonnet-5",
      "claude-sonnet-4-6",
      "claude-haiku-4-5",
    ]);
  });

  it("places discovered Claude releases the catalog does not know yet at the top of their family", () => {
    expect(
      mergeDynamicModelOptions({
        provider: "claudeAgent",
        staticOptions: [
          { slug: "claude-fable-5", name: "Claude Fable 5" },
          { slug: "claude-opus-5", name: "Claude Opus 5" },
        ],
        dynamicModels: [
          { slug: "claude-opus-5", name: "Claude Opus 5" },
          { slug: "claude-opus-6", name: "Claude Opus 6" },
          { slug: "claude-fable-6[1m]", name: "Fable" },
          { slug: "enterprise-model", name: "Enterprise Model" },
        ],
      }).map((option) => ({ slug: option.slug, name: option.name })),
    ).toEqual([
      { slug: "enterprise-model", name: "Enterprise Model" },
      { slug: "claude-fable-6", name: "Claude Fable 6" },
      { slug: "claude-fable-5", name: "Claude Fable 5" },
      { slug: "claude-opus-6", name: "Claude Opus 6" },
      { slug: "claude-opus-5", name: "Claude Opus 5" },
    ]);
  });

  // Claude Code 2.1.280's supportedModels() payload, captured from the live CLI.
  const LIVE_CLAUDE_DISCOVERY = [
    { slug: "default", resolvedModel: "claude-opus-5-5[1m]", name: "Default (recommended)" },
    { slug: "opus[1m]", resolvedModel: "claude-opus-5-5[1m]", name: "Opus (1M context)" },
    { slug: "claude-fable-5-1[1m]", resolvedModel: "claude-fable-5-1", name: "Fable" },
    { slug: "sonnet", resolvedModel: "claude-sonnet-5", name: "Sonnet" },
    { slug: "haiku", resolvedModel: "claude-haiku-4-5-20251001", name: "Haiku" },
  ];

  it("keeps the curated Claude catalog order and names for the live CLI catalog", () => {
    expect(
      mergeDynamicModelOptions({
        provider: "claudeAgent",
        staticOptions: getAppModelOptions("claudeAgent", []),
        dynamicModels: LIVE_CLAUDE_DISCOVERY,
      }).map((option) => ({ slug: option.slug, name: option.name })),
    ).toEqual(
      MODEL_OPTIONS_BY_PROVIDER.claudeAgent.map((model) => ({
        slug: model.slug,
        name: model.name,
      })),
    );
  });

  it("lists a newer release behind a Claude alias under its own id below Fable", () => {
    const options = mergeDynamicModelOptions({
      provider: "claudeAgent",
      staticOptions: getAppModelOptions("claudeAgent", []),
      dynamicModels: LIVE_CLAUDE_DISCOVERY.map((model) =>
        model.slug === "opus[1m]" ? { ...model, resolvedModel: "claude-opus-6[1m]" } : model,
      ),
    }).map((option) => ({ slug: option.slug, name: option.name }));

    expect(options.slice(0, 5)).toEqual([
      { slug: "claude-fable-5-1", name: "Claude Fable 5.1" },
      { slug: "claude-fable-5", name: "Claude Fable 5" },
      { slug: "claude-opus-6", name: "Claude Opus 6" },
      { slug: "claude-opus-5-5", name: "Claude Opus 5.5" },
      { slug: "claude-opus-5", name: "Claude Opus 5" },
    ]);
    expect(options).toHaveLength(MODEL_OPTIONS_BY_PROVIDER.claudeAgent.length + 1);
  });

  it.each(["opencode"] as const)(
    "drops a bare %s custom slug that uniquely matches a discovered scoped row",
    (provider) => {
      expect(
        mergeDynamicModelOptions({
          provider,
          staticOptions: [
            {
              slug: "muse-spark-1.3-contributor",
              name: "muse-spark-1.3-contributor",
              isCustom: true,
            },
          ],
          dynamicModels: [
            {
              slug: "opencode-go/muse-spark-1.3-contributor",
              name: "Muse Spark 1.3 Contributor",
              upstreamProviderId: "opencode-go",
              upstreamProviderName: "OpenCode Go",
            },
            {
              slug: "opencode-go/deepseek-v4-flash",
              name: "DeepSeek V4 Flash",
              upstreamProviderId: "opencode-go",
              upstreamProviderName: "OpenCode Go",
            },
          ],
        }).map((option) => option.slug),
      ).toEqual(["opencode-go/muse-spark-1.3-contributor", "opencode-go/deepseek-v4-flash"]);
    },
  );

  it.each(["opencode"] as const)(
    "keeps a bare %s custom slug when multiple discovered rows share its model id",
    (provider) => {
      expect(
        mergeDynamicModelOptions({
          provider,
          staticOptions: [{ slug: "shared-model", name: "shared-model", isCustom: true }],
          dynamicModels: [
            { slug: "provider-a/shared-model", name: "Shared Model (A)" },
            { slug: "provider-b/shared-model", name: "Shared Model (B)" },
          ],
        }).map((option) => option.slug),
      ).toEqual(["provider-a/shared-model", "provider-b/shared-model", "shared-model"]);
    },
  );

  it.each(["opencode"] as const)(
    "keeps scoped %s custom slugs that do not exactly match a discovered row",
    (provider) => {
      expect(
        mergeDynamicModelOptions({
          provider,
          staticOptions: [
            { slug: "other-host/muse-spark-1.3-contributor", name: "custom", isCustom: true },
          ],
          dynamicModels: [
            { slug: "opencode-go/muse-spark-1.3-contributor", name: "Muse Spark 1.3 Contributor" },
          ],
        }).map((option) => option.slug),
      ).toEqual([
        "opencode-go/muse-spark-1.3-contributor",
        "other-host/muse-spark-1.3-contributor",
      ]);
    },
  );
});

describe("providerModelOptionProvenanceLabel", () => {
  it("prefers the discovered upstream provider name", () => {
    expect(
      providerModelOptionProvenanceLabel({
        provider: "opencode",
        option: {
          slug: "opencode-go/deepseek-v4-flash",
          name: "DeepSeek V4 Flash",
          upstreamProviderId: "opencode-go",
          upstreamProviderName: "OpenCode Go",
        },
      }),
    ).toBe("OpenCode Go");
  });

  it("falls back to a humanized slug provider, then the Saint provider", () => {
    expect(
      providerModelOptionProvenanceLabel({
        provider: "opencode",
        option: {
          slug: "local-runtime/deepseek-v4-flash",
          name: "DeepSeek V4 Flash",
        },
      }),
    ).toBe("Local Runtime");
    expect(
      providerModelOptionProvenanceLabel({
        provider: "opencode",
        option: { slug: "auto", name: "Auto" },
      }),
    ).toBe("OpenCode");
  });
});

describe("groupProviderModelOptionsWithFavorites", () => {
  it("adds a favourites group ahead of the normal provider groups", () => {
    const options = [
      {
        slug: "anthropic/claude-sonnet",
        name: "Claude Sonnet",
        upstreamProviderId: "anthropic",
        upstreamProviderName: "Anthropic",
      },
      {
        slug: "openai/gpt-5",
        name: "GPT-5",
        upstreamProviderId: "openai",
        upstreamProviderName: "OpenAI",
      },
    ] satisfies ProviderModelOption[];

    const groupedOptions = groupProviderModelOptionsWithFavorites({
      options,
      favoriteSlugs: new Set(["openai/gpt-5"]),
    });

    expect(groupedOptions.map((group) => group.label)).toEqual(["Favourites", "Anthropic"]);
    expect(groupedOptions[0]?.options.map((option) => option.slug)).toEqual(["openai/gpt-5"]);
    expect(groupedOptions.flatMap((group) => group.options.map((option) => option.slug))).toEqual([
      "openai/gpt-5",
      "anthropic/claude-sonnet",
    ]);
  });
});

describe("collapsible model group helpers", () => {
  it("enables collapsible sections only for long grouped lists while not searching", () => {
    expect(shouldUseCollapsibleModelGroups(2, false)).toBe(false);
    expect(shouldUseCollapsibleModelGroups(3, false)).toBe(true);
    expect(shouldUseCollapsibleModelGroups(4, true)).toBe(false);
  });

  it("keeps favourites and the active model group expanded by default", () => {
    expect(
      resolveModelGroupDefaultOpen({
        groupKey: "__favorites__",
        options: [{ slug: "openai/gpt-5", name: "GPT-5" }],
        activeModel: "anthropic/claude-sonnet",
        groupCount: 4,
      }),
    ).toBe(true);
    expect(
      resolveModelGroupDefaultOpen({
        groupKey: "openai",
        options: [{ slug: "openai/gpt-5", name: "GPT-5" }],
        activeModel: "openai/gpt-5",
        groupCount: 4,
      }),
    ).toBe(true);
    expect(
      resolveModelGroupDefaultOpen({
        groupKey: "anthropic",
        options: [{ slug: "anthropic/claude-sonnet", name: "Claude Sonnet" }],
        activeModel: "openai/gpt-5",
        groupCount: 4,
      }),
    ).toBe(false);
  });
});
