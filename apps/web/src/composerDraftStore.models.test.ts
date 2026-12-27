import { scopeLocalThread } from "@saint/shared/hostId";
import { ProviderInstanceId, ThreadId, type ModelSelection } from "@saint/contracts";
import { beforeEach, describe, expect, it } from "vitest";
import {
  deriveEffectiveComposerModelState,
  resolvePreferredComposerModelSelection,
  useComposerDraftStore,
} from "./composerDraftStore";
import {
  AppSettingsSchema,
  LAST_USED_MODEL_VALUE,
  MODEL_DEFAULT_EFFORT_VALUE,
} from "./appSettings";
import { normalizeModelSelection, resolveDefaultModelSelection } from "./composerDraftModels";
import {
  modelSelection,
  providerModelOptions,
  resetComposerDraftStore,
} from "./composerDraftStoreTestFixtures";

describe("resolvePreferredComposerModelSelection", () => {
  it("preserves a case-insensitive 1M Claude model variant during normalization", () => {
    expect(
      normalizeModelSelection({ provider: "claudeAgent", model: "claude-fable-5-1[1M]" }),
    ).toEqual(modelSelection("claudeAgent", "claude-fable-5-1[1m]"));
    expect(
      normalizeModelSelection({
        provider: "claudeAgent",
        model: "claude-fable-5-1[1m]",
        options: { autoCompactWindow: "200k" },
      }),
    ).toEqual(modelSelection("claudeAgent", "claude-fable-5-1[1m]", { autoCompactWindow: "200k" }));
  });

  it("prefers the active draft provider selection over thread and project defaults", () => {
    expect(
      resolvePreferredComposerModelSelection({
        draft: {
          modelSelectionByProvider: {
            claudeAgent: modelSelection("claudeAgent", "claude-opus-4-6", {
              effort: "max",
            }),
          },
          activeProvider: "claudeAgent",
        },
        threadModelSelection: modelSelection("codex", "gpt-5"),
        projectModelSelection: modelSelection("codex", "gpt-5.4"),
      }),
    ).toEqual(
      modelSelection("claudeAgent", "claude-opus-4-6", {
        effort: "max",
      }),
    );
  });

  it("uses only the active provider selection for terminal-first promotion", () => {
    const openCodeSelection = modelSelection("opencode", "openai/gpt-5", { variant: "high" });
    expect(
      resolvePreferredComposerModelSelection({
        draft: {
          modelSelectionByProvider: {
            codex: modelSelection("codex", "gpt-5.6-sol", { reasoningEffort: "ultra" }),
            opencode: openCodeSelection,
          },
          activeProvider: "opencode",
        },
        threadModelSelection: null,
        projectModelSelection: null,
      }),
    ).toEqual(openCodeSelection);
  });

  it("does not infer an active instance from arbitrary same-provider draft selections", () => {
    const resolved = resolvePreferredComposerModelSelection({
      draft: {
        modelSelectionByProvider: {
          claude_work: modelSelection(
            "claudeAgent",
            "claude-sonnet-work",
            undefined,
            "claude_work",
          ),
          claude_personal: modelSelection(
            "claudeAgent",
            "claude-sonnet-personal",
            undefined,
            "claude_personal",
          ),
        },
        activeProvider: null,
      },
      threadModelSelection: null,
      projectModelSelection: null,
      defaultProvider: "claudeAgent",
      resolveProviderForInstanceId: (instanceId) =>
        instanceId === ProviderInstanceId.makeUnsafe("claude_work") ||
        instanceId === ProviderInstanceId.makeUnsafe("claude_personal")
          ? "claudeAgent"
          : null,
    });

    expect(resolved).toEqual({
      provider: "claudeAgent",
      instanceId: "claudeAgent",
      model: "claude-opus-5-5",
    });
  });
});

describe("persisted selections of removed providers", () => {
  it.each(["cursor", "devin", "droid", "grok", "omp", "pi"])(
    "drops a saved %s selection",
    (provider) => {
      expect(
        normalizeModelSelection({ provider, instanceId: `${provider}_work`, model: "old-model" }),
      ).toBeNull();
    },
  );
});

describe("composerDraftStore modelSelection", () => {
  const threadId = ThreadId.makeUnsafe("thread-model-options");

  beforeEach(() => {
    resetComposerDraftStore();
  });

  it("preserves provider instance ids when reusing existing model options", () => {
    const store = useComposerDraftStore.getState();
    store.setModelSelection(
      scopeLocalThread(threadId),
      modelSelection("codex", "gpt-5.3-codex", { reasoningEffort: "xhigh" }, "codex_work"),
    );

    store.setModelSelection(
      scopeLocalThread(threadId),
      modelSelection("codex", "gpt-5.4", undefined, "codex_work"),
    );

    expect(
      useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(threadId)]
        ?.modelSelectionByProvider.codex_work,
    ).toEqual(modelSelection("codex", "gpt-5.4", { reasoningEffort: "xhigh" }, "codex_work"));
  });

  it("keeps same-provider instance selections in separate draft slots", () => {
    const store = useComposerDraftStore.getState();
    const personal = modelSelection(
      "claudeAgent",
      "claude-sonnet-personal",
      undefined,
      "claude_personal",
    );
    const work = modelSelection(
      "claudeAgent",
      "claude-sonnet-work",
      { effort: "max" },
      "claude_work",
    );

    store.setModelSelection(scopeLocalThread(threadId), personal);
    store.setModelSelection(scopeLocalThread(threadId), work);

    const selections =
      useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(threadId)]
        ?.modelSelectionByProvider;
    expect(selections?.claude_personal).toEqual(personal);
    expect(selections?.claude_work).toEqual(work);
  });

  it.each(["max"])(
    "retains runtime-discovered Codex %s effort in thread and sticky selections",
    (reasoningEffort) => {
      const store = useComposerDraftStore.getState();
      const selection = modelSelection("codex", "gpt-5.6-sol", { reasoningEffort });

      store.setModelSelection(scopeLocalThread(threadId), selection);
      store.setStickyModelSelection(selection);

      const state = useComposerDraftStore.getState();
      expect(
        state.draftsByThreadId[scopeLocalThread(threadId)]?.modelSelectionByProvider.codex,
      ).toEqual(selection);
      expect(state.stickyModelSelectionByProvider.codex).toEqual(selection);
    },
  );

  it("drops malformed Codex reasoning efforts while preserving other options", () => {
    const store = useComposerDraftStore.getState();

    store.setProviderModelOptions(
      scopeLocalThread(threadId),
      "codex",
      { reasoningEffort: "   ", fastMode: true },
      { model: "gpt-5.6-sol" },
    );

    expect(
      useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(threadId)]
        ?.modelSelectionByProvider.codex,
    ).toEqual(modelSelection("codex", "gpt-5.6-sol", { fastMode: true }));
  });

  it("seeds a per-provider model selection without switching the active provider", () => {
    const store = useComposerDraftStore.getState();
    store.setModelSelection(scopeLocalThread(threadId), modelSelection("codex", "gpt-5.4"));

    store.seedModelSelection(
      scopeLocalThread(threadId),
      modelSelection("claudeAgent", "claude-opus-4-5"),
    );

    const draft = useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(threadId)];
    expect(draft?.activeProvider).toBe("codex");
    expect(draft?.modelSelectionByProvider.codex).toEqual(modelSelection("codex", "gpt-5.4"));
    expect(draft?.modelSelectionByProvider.claudeAgent).toEqual(
      modelSelection("claudeAgent", "claude-opus-4-5"),
    );
    // A later explicit pick can still switch providers — the seed is only a default.
    store.setModelSelection(
      scopeLocalThread(threadId),
      modelSelection("claudeAgent", "claude-fable-5"),
    );
    expect(
      useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(threadId)]?.activeProvider,
    ).toBe("claudeAgent");
  });

  it("does not create an active provider when seeding an untouched draft", () => {
    const store = useComposerDraftStore.getState();

    store.seedModelSelection(
      scopeLocalThread(threadId),
      modelSelection("claudeAgent", "claude-opus-4-5"),
    );

    const draft = useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(threadId)];
    expect(draft?.activeProvider).toBeNull();
    expect(draft?.modelSelectionByProvider.claudeAgent).toEqual(
      modelSelection("claudeAgent", "claude-opus-4-5"),
    );
  });

  it("stores Antigravity base models and effort options separately", () => {
    const store = useComposerDraftStore.getState();
    const selection = modelSelection("antigravity", "Gemini 3.5 Flash", {
      reasoningEffort: "high",
    });

    store.setModelSelection(scopeLocalThread(threadId), selection);
    store.setStickyModelSelection(selection);

    const state = useComposerDraftStore.getState();
    expect(
      state.draftsByThreadId[scopeLocalThread(threadId)]?.modelSelectionByProvider.antigravity,
    ).toEqual(selection);
    expect(state.draftsByThreadId[scopeLocalThread(threadId)]?.activeProvider).toBe("antigravity");
    expect(state.stickyModelSelectionByProvider.antigravity).toEqual(selection);
    expect(state.stickyActiveProvider).toBe("antigravity");
  });

  it("replaces only the targeted provider options on the current model selection", () => {
    const store = useComposerDraftStore.getState();

    store.setModelSelection(
      scopeLocalThread(threadId),
      modelSelection("claudeAgent", "claude-opus-4-6", {
        effort: "max",
        fastMode: true,
      }),
    );
    store.setStickyModelSelection(
      modelSelection("claudeAgent", "claude-opus-4-6", {
        effort: "max",
        fastMode: true,
      }),
    );

    store.setProviderModelOptions(
      scopeLocalThread(threadId),
      "claudeAgent",
      {
        thinking: false,
      },
      { persistSticky: true },
    );

    expect(
      useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(threadId)]
        ?.modelSelectionByProvider.claudeAgent,
    ).toEqual(
      modelSelection("claudeAgent", "claude-opus-4-6", {
        thinking: false,
      }),
    );
    expect(useComposerDraftStore.getState().stickyModelSelectionByProvider.claudeAgent).toEqual(
      modelSelection("claudeAgent", "claude-opus-4-6", {
        thinking: false,
      }),
    );
  });

  it("keeps explicit default-state overrides on the selection", () => {
    const store = useComposerDraftStore.getState();

    store.setModelSelection(
      scopeLocalThread(threadId),
      modelSelection("claudeAgent", "claude-opus-4-6", {
        effort: "max",
      }),
    );

    store.setProviderModelOptions(scopeLocalThread(threadId), "claudeAgent", {
      thinking: true,
    });

    expect(
      useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(threadId)]
        ?.modelSelectionByProvider.claudeAgent,
    ).toEqual(
      modelSelection("claudeAgent", "claude-opus-4-6", {
        thinking: true,
      }),
    );
    expect(useComposerDraftStore.getState().stickyModelSelectionByProvider).toEqual({});
  });

  it("persists Auto effort on Claude selections and preserves it across Claude model switches", () => {
    const store = useComposerDraftStore.getState();

    store.setModelSelection(
      scopeLocalThread(threadId),
      modelSelection("claudeAgent", "claude-sonnet-4-6"),
    );

    store.setProviderModelOptions(scopeLocalThread(threadId), "claudeAgent", {
      effort: "auto",
    });

    expect(
      useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(threadId)]
        ?.modelSelectionByProvider.claudeAgent,
    ).toEqual(
      modelSelection("claudeAgent", "claude-sonnet-4-6", {
        effort: "auto",
      }),
    );

    store.setModelSelection(
      scopeLocalThread(threadId),
      modelSelection("claudeAgent", "claude-opus-4-6"),
    );

    expect(
      useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(threadId)]
        ?.modelSelectionByProvider.claudeAgent,
    ).toEqual(
      modelSelection("claudeAgent", "claude-opus-4-6", {
        effort: "auto",
      }),
    );
  });

  it("keeps explicit off/default codex overrides on the selection", () => {
    const store = useComposerDraftStore.getState();

    store.setModelSelection(
      scopeLocalThread(threadId),
      modelSelection("codex", "gpt-5.4", { fastMode: true }),
    );

    store.setProviderModelOptions(scopeLocalThread(threadId), "codex", {
      reasoningEffort: "high",
      fastMode: false,
    });

    expect(
      useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(threadId)]
        ?.modelSelectionByProvider.codex,
    ).toEqual(
      modelSelection("codex", "gpt-5.4", {
        reasoningEffort: "high",
        fastMode: false,
      }),
    );
  });

  it.each([{ label: "omitted", options: undefined }])(
    "updates only the draft when sticky persistence is $label",
    ({ options }) => {
      const store = useComposerDraftStore.getState();

      store.setStickyModelSelection(
        modelSelection("claudeAgent", "claude-opus-4-6", { effort: "max" }),
      );
      store.setModelSelection(
        scopeLocalThread(threadId),
        modelSelection("claudeAgent", "claude-opus-4-6", { effort: "max" }),
      );

      store.setProviderModelOptions(
        scopeLocalThread(threadId),
        "claudeAgent",
        { thinking: false },
        options,
      );

      expect(
        useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(threadId)]
          ?.modelSelectionByProvider.claudeAgent,
      ).toEqual(
        modelSelection("claudeAgent", "claude-opus-4-6", {
          thinking: false,
        }),
      );
      expect(useComposerDraftStore.getState().stickyModelSelectionByProvider.claudeAgent).toEqual(
        modelSelection("claudeAgent", "claude-opus-4-6", { effort: "max" }),
      );
    },
  );

  it("does not clear other provider options when setting options for a single provider", () => {
    const store = useComposerDraftStore.getState();

    // Set options for both providers
    store.setModelOptions(
      scopeLocalThread(threadId),
      providerModelOptions({
        codex: { fastMode: true },
        claudeAgent: { effort: "max" },
      }),
    );

    // Now set options for only codex — claudeAgent should be untouched
    store.setModelOptions(
      scopeLocalThread(threadId),
      providerModelOptions({ codex: { reasoningEffort: "xhigh" } }),
    );

    const draft = useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(threadId)];
    expect(draft?.modelSelectionByProvider.codex?.options).toEqual({ reasoningEffort: "xhigh" });
    expect(draft?.modelSelectionByProvider.claudeAgent?.options).toEqual({ effort: "max" });
  });

  it("preserves other provider options when switching the active model selection", () => {
    const store = useComposerDraftStore.getState();

    store.setModelOptions(
      scopeLocalThread(threadId),
      providerModelOptions({
        codex: { fastMode: true },
        claudeAgent: { effort: "max" },
      }),
    );

    store.setModelSelection(
      scopeLocalThread(threadId),
      modelSelection("claudeAgent", "claude-opus-4-6"),
    );

    const draft = useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(threadId)];
    expect(draft?.modelSelectionByProvider.claudeAgent).toEqual(
      modelSelection("claudeAgent", "claude-opus-4-6", { effort: "max" }),
    );
    expect(draft?.modelSelectionByProvider.codex?.options).toEqual({ fastMode: true });
    expect(draft?.activeProvider).toBe("claudeAgent");
  });

  it("creates the first sticky snapshot from provider option changes", () => {
    const store = useComposerDraftStore.getState();

    store.setModelSelection(scopeLocalThread(threadId), modelSelection("codex", "gpt-5.4"));

    store.setProviderModelOptions(
      scopeLocalThread(threadId),
      "codex",
      {
        fastMode: true,
      },
      { persistSticky: true },
    );

    expect(useComposerDraftStore.getState().stickyModelSelectionByProvider.codex).toEqual(
      modelSelection("codex", "gpt-5.4", {
        fastMode: true,
      }),
    );
  });

  it("prefers the active OpenCode thread model over a stale draft default when runtime models are available", () => {
    const state = deriveEffectiveComposerModelState({
      draft: {
        modelSelectionByProvider: {
          opencode: modelSelection("opencode", "openai/gpt-5"),
        },
        activeProvider: "opencode",
      },
      selectedProvider: "opencode",
      threadModelSelection: modelSelection("opencode", "opencode/gpt-5-nano"),
      projectModelSelection: null,
      customModelsByProvider: {
        codex: [],
        claudeAgent: [],
        antigravity: [],
        opencode: [],
      },
      availableModelOptionsByProvider: {
        opencode: [{ slug: "opencode/gpt-5-nano", name: "GPT-5 Nano" }],
      },
    });

    expect(state.selectedModel).toBe("opencode/gpt-5-nano");
  });

  it("uses only the selected instance's draft model and options", () => {
    const state = deriveEffectiveComposerModelState({
      draft: {
        modelSelectionByProvider: {
          codex_work: modelSelection(
            "codex",
            "gpt-5-work",
            { reasoningEffort: "xhigh" },
            "codex_work",
          ),
          codex_personal: modelSelection(
            "codex",
            "gpt-5-personal",
            { reasoningEffort: "low" },
            "codex_personal",
          ),
        },
        activeProvider: "codex",
      },
      selectedProvider: "codex",
      selectedProviderInstanceId: "codex_work",
      threadModelSelection: null,
      projectModelSelection: null,
      customModelsByProvider: {
        codex: ["gpt-5-work", "gpt-5-personal"],
        claudeAgent: [],
        antigravity: [],
        opencode: [],
      },
    });

    expect(state.selectedModel).toBe("gpt-5-work");
    expect(state.modelOptions?.codex).toEqual({ reasoningEffort: "xhigh" });
  });

  it("preserves the persisted OpenCode thread model when discovery omits it", () => {
    const state = deriveEffectiveComposerModelState({
      draft: {
        modelSelectionByProvider: {},
        activeProvider: "opencode",
      },
      selectedProvider: "opencode",
      threadModelSelection: modelSelection("opencode", "openai/gpt-5.4"),
      projectModelSelection: null,
      customModelsByProvider: {
        codex: [],
        claudeAgent: [],
        antigravity: [],
        opencode: [],
      },
      availableModelOptionsByProvider: {
        opencode: [
          { slug: "openai/gpt-5-codex", name: "GPT-5-Codex" },
          { slug: "openai/gpt-5.4-mini", name: "GPT-5.4 Mini" },
        ],
      },
    });

    expect(state.selectedModel).toBe("openai/gpt-5.4");
  });

  it("falls back to the first exposed OpenCode runtime model when the draft selection is stale", () => {
    const state = deriveEffectiveComposerModelState({
      draft: {
        modelSelectionByProvider: {
          opencode: modelSelection("opencode", "openai/gpt-5"),
        },
        activeProvider: "opencode",
      },
      selectedProvider: "opencode",
      threadModelSelection: null,
      projectModelSelection: null,
      customModelsByProvider: {
        codex: [],
        claudeAgent: [],
        antigravity: [],
        opencode: [],
      },
      availableModelOptionsByProvider: {
        opencode: [
          { slug: "opencode/gpt-5-nano", name: "GPT-5 Nano" },
          { slug: "opencode/big-pickle", name: "Big Pickle" },
        ],
      },
    });

    expect(state.selectedModel).toBe("opencode/gpt-5-nano");
  });
});

describe("composerDraftStore setModelSelection", () => {
  const threadId = ThreadId.makeUnsafe("thread-model");

  beforeEach(() => {
    resetComposerDraftStore();
  });

  it("drops a runtime Codex effort when switching models before terminal promotion", () => {
    const store = useComposerDraftStore.getState();
    store.setModelSelectionAndSticky(
      scopeLocalThread(threadId),
      modelSelection("codex", "gpt-5.6-sol", {
        reasoningEffort: "ultra",
        fastMode: true,
      }),
    );

    store.setModelSelectionAndSticky(
      scopeLocalThread(threadId),
      modelSelection("codex", "gpt-5.4"),
    );

    const state = useComposerDraftStore.getState();
    const draft = state.draftsByThreadId[scopeLocalThread(threadId)];
    const expectedSelection = modelSelection("codex", "gpt-5.4", { fastMode: true });
    expect(draft?.modelSelectionByProvider.codex).toEqual(expectedSelection);
    expect(state.stickyModelSelectionByProvider.codex).toEqual(expectedSelection);
    expect(
      resolvePreferredComposerModelSelection({
        draft,
        threadModelSelection: null,
        projectModelSelection: null,
      }),
    ).toEqual(expectedSelection);
  });

  it("retains a runtime Codex effort when reselecting the same model", () => {
    const store = useComposerDraftStore.getState();
    const selection = modelSelection("codex", "gpt-5.6-sol", {
      reasoningEffort: "max",
      fastMode: true,
    });
    store.setModelSelectionAndSticky(scopeLocalThread(threadId), selection);

    store.setModelSelectionAndSticky(
      scopeLocalThread(threadId),
      modelSelection("codex", "gpt-5.6-sol"),
    );

    const state = useComposerDraftStore.getState();
    expect(
      state.draftsByThreadId[scopeLocalThread(threadId)]?.modelSelectionByProvider.codex,
    ).toEqual(selection);
    expect(state.stickyModelSelectionByProvider.codex).toEqual(selection);
  });

  it("preserves a built-in Codex effort supported by both models", () => {
    const store = useComposerDraftStore.getState();
    store.setModelSelectionAndSticky(
      scopeLocalThread(threadId),
      modelSelection("codex", "gpt-5.5", { reasoningEffort: "xhigh", fastMode: true }),
    );

    store.setModelSelectionAndSticky(
      scopeLocalThread(threadId),
      modelSelection("codex", "gpt-5.4"),
    );

    const expectedSelection = modelSelection("codex", "gpt-5.4", {
      reasoningEffort: "xhigh",
      fastMode: true,
    });
    const state = useComposerDraftStore.getState();
    expect(
      state.draftsByThreadId[scopeLocalThread(threadId)]?.modelSelectionByProvider.codex,
    ).toEqual(expectedSelection);
    expect(state.stickyModelSelectionByProvider.codex).toEqual(expectedSelection);
  });

  it("uses destination defaults when switching providers without saved state", () => {
    const store = useComposerDraftStore.getState();
    store.setModelSelectionAndSticky(
      scopeLocalThread(threadId),
      modelSelection("codex", "gpt-5.6-sol", { reasoningEffort: "ultra" }),
    );

    store.setModelSelectionAndSticky(
      scopeLocalThread(threadId),
      modelSelection("claudeAgent", "claude-opus-4-6"),
    );

    const state = useComposerDraftStore.getState();
    expect(
      state.draftsByThreadId[scopeLocalThread(threadId)]?.modelSelectionByProvider.claudeAgent,
    ).toEqual(modelSelection("claudeAgent", "claude-opus-4-6"));
    expect(state.stickyModelSelectionByProvider.claudeAgent).toEqual(
      modelSelection("claudeAgent", "claude-opus-4-6"),
    );
  });
});

describe("composerDraftStore sticky composer settings", () => {
  beforeEach(() => {
    resetComposerDraftStore();
  });

  it("stores a sticky model selection", () => {
    const store = useComposerDraftStore.getState();

    store.setStickyModelSelection(
      modelSelection("codex", "gpt-5.3-codex", {
        reasoningEffort: "medium",
        fastMode: true,
      }),
    );

    expect(useComposerDraftStore.getState().stickyModelSelectionByProvider.codex).toEqual(
      modelSelection("codex", "gpt-5.3-codex", {
        reasoningEffort: "medium",
        fastMode: true,
      }),
    );
    expect(useComposerDraftStore.getState().stickyActiveProvider).toBe("codex");
  });

  it("carries a Codex context window over to new threads", () => {
    useComposerDraftStore
      .getState()
      .setStickyModelSelection(
        modelSelection("codex", "gpt-5.6", { reasoningEffort: "high", contextWindow: "872k" }),
      );
    expect(useComposerDraftStore.getState().stickyModelSelectionByProvider.codex).toEqual(
      modelSelection("codex", "gpt-5.6", { reasoningEffort: "high", contextWindow: "872k" }),
    );
  });

  it("preserves Claude Auto support through sticky updates, options, and hydration", () => {
    const store = useComposerDraftStore.getState();
    const threadId = ThreadId.makeUnsafe("thread-claude-auto-capability");
    const selection: ModelSelection = {
      provider: "claudeAgent",
      model: "claude-haiku-4-5",
      supportsAutoMode: false,
    };

    store.setModelSelectionAndSticky(scopeLocalThread(threadId), selection);
    store.setProviderModelOptions(
      scopeLocalThread(threadId),
      "claudeAgent",
      { effort: "high" },
      { persistSticky: true },
    );

    const state = useComposerDraftStore.getState();
    expect(
      state.draftsByThreadId[scopeLocalThread(threadId)]?.modelSelectionByProvider.claudeAgent,
    ).toEqual({
      ...selection,
      options: { effort: "high" },
    });
    expect(state.stickyModelSelectionByProvider.claudeAgent).toEqual({
      ...selection,
      options: { effort: "high" },
    });

    const persistApi = useComposerDraftStore.persist as unknown as {
      getOptions: () => {
        merge: (persistedState: unknown, currentState: unknown) => unknown;
      };
    };
    const merged = persistApi.getOptions().merge(
      {
        draftsByThreadId: {
          [scopeLocalThread(threadId)]: state.draftsByThreadId[scopeLocalThread(threadId)],
        },
        draftThreadsByThreadId: {},
        projectDraftThreadIdByProjectId: {},
        stickyModelSelectionByProvider: {
          claudeAgent: state.stickyModelSelectionByProvider.claudeAgent,
        },
        stickyActiveProvider: "claudeAgent",
      },
      useComposerDraftStore.getState(),
    ) as {
      draftsByThreadId: typeof state.draftsByThreadId;
      stickyModelSelectionByProvider: Partial<Record<ModelSelection["provider"], ModelSelection>>;
    };

    const hydratedClaudeSelection =
      merged.draftsByThreadId[scopeLocalThread(threadId)]?.modelSelectionByProvider.claudeAgent;
    expect(
      hydratedClaudeSelection?.provider === "claudeAgent"
        ? hydratedClaudeSelection.supportsAutoMode
        : undefined,
    ).toBe(false);
    expect(merged.stickyModelSelectionByProvider.claudeAgent).toMatchObject({
      supportsAutoMode: false,
    });
  });

  it("does not copy Claude Auto support metadata to a different model", () => {
    const store = useComposerDraftStore.getState();
    const threadId = ThreadId.makeUnsafe("thread-claude-auto-model-switch");
    store.setModelSelection(scopeLocalThread(threadId), {
      provider: "claudeAgent",
      model: "claude-haiku-4-5",
      supportsAutoMode: false,
    });

    store.setModelSelection(scopeLocalThread(threadId), {
      provider: "claudeAgent",
      model: "claude-sonnet-5",
    });

    expect(
      useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(threadId)]
        ?.modelSelectionByProvider.claudeAgent,
    ).toEqual({
      provider: "claudeAgent",
      model: "claude-sonnet-5",
    });
  });

  it("preserves current sticky model fields during storage-version migration", () => {
    const persistApi = useComposerDraftStore.persist as unknown as {
      getOptions: () => {
        migrate: (persistedState: unknown, version: number) => unknown;
      };
    };
    const migratedState = persistApi.getOptions().migrate(
      {
        draftsByThreadId: {},
        draftThreadsByThreadId: {},
        projectDraftThreadIdByProjectId: {},
        stickyModelSelectionByProvider: {
          claudeAgent: modelSelection("claudeAgent", "claude-opus-4-6", {
            effort: "max",
          }),
        },
        stickyActiveProvider: "claudeAgent",
        stickyProvider: "codex",
        stickyModel: "gpt-5",
      },
      4,
    ) as {
      stickyModelSelectionByProvider: Partial<Record<ModelSelection["provider"], ModelSelection>>;
      stickyActiveProvider: ModelSelection["provider"] | null;
    };

    expect(migratedState.stickyModelSelectionByProvider.claudeAgent).toEqual(
      modelSelection("claudeAgent", "claude-opus-4-6", {
        effort: "max",
      }),
    );
    expect(migratedState.stickyActiveProvider).toBe("claudeAgent");
  });

  it("applies sticky activeProvider to new drafts", () => {
    const store = useComposerDraftStore.getState();
    const threadId = ThreadId.makeUnsafe("thread-sticky-active-provider");

    store.setStickyModelSelection(modelSelection("claudeAgent", "claude-opus-4-6"));
    store.applyStickyState(scopeLocalThread(threadId));

    expect(
      useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(threadId)],
    ).toMatchObject({
      modelSelectionByProvider: {
        claudeAgent: modelSelection("claudeAgent", "claude-opus-4-6"),
      },
      activeProvider: "claudeAgent",
    });
  });
  it("starts a new draft on the pinned default model and effort instead of the last used one", () => {
    const store = useComposerDraftStore.getState();
    const threadId = ThreadId.makeUnsafe("thread-pinned-default");
    store.setStickyModelSelection(modelSelection("codex", "gpt-5.4", { reasoningEffort: "low" }));
    const pinned = modelSelection("claudeAgent", "claude-opus-4-6", { effort: "high" });

    store.applyStickyState(scopeLocalThread(threadId), pinned);

    const draft = useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(threadId)];
    expect(draft?.activeProvider).toBe("claudeAgent");
    expect(draft?.modelSelectionByProvider.claudeAgent).toEqual(pinned);
    // The last-used selection stays available when the user switches provider by hand.
    expect(draft?.modelSelectionByProvider.codex).toEqual(
      modelSelection("codex", "gpt-5.4", { reasoningEffort: "low" }),
    );
  });

  it("keeps a pinned default working when nothing was used yet", () => {
    const threadId = ThreadId.makeUnsafe("thread-pinned-no-sticky");
    const pinned = modelSelection("codex", "gpt-5.4", { reasoningEffort: "high" });

    useComposerDraftStore.getState().applyStickyState(scopeLocalThread(threadId), pinned);

    expect(
      useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(threadId)],
    ).toMatchObject({ activeProvider: "codex", modelSelectionByProvider: { codex: pinned } });
  });

  it("overrides a sticky activeProvider with the saved default provider on a fresh draft", () => {
    const store = useComposerDraftStore.getState();
    const threadId = ThreadId.makeUnsafe("thread-sticky-saved-default");
    store.setStickyModelSelection(modelSelection("antigravity", "sticky-model"));
    store.applyStickyState(scopeLocalThread(threadId));
    store.setModelSelection(scopeLocalThread(threadId), modelSelection("opencode", "adaptive"));
    expect(
      useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(threadId)],
    ).toMatchObject({
      modelSelectionByProvider: {
        antigravity: modelSelection("antigravity", "sticky-model"),
        opencode: modelSelection("opencode", "adaptive"),
      },
      activeProvider: "opencode",
    });
  });

  it("does not overwrite existing model-scoped options with another sticky model", () => {
    const store = useComposerDraftStore.getState();
    const threadId = ThreadId.makeUnsafe("thread-sticky-model-scope");
    const currentSelection = modelSelection("codex", "gpt-5.4", {
      reasoningEffort: "xhigh",
    });
    store.setStickyModelSelection(
      modelSelection("codex", "gpt-5.6-sol", { reasoningEffort: "ultra" }),
    );
    store.setModelSelection(scopeLocalThread(threadId), currentSelection);

    store.applyStickyState(scopeLocalThread(threadId));

    expect(
      useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(threadId)]
        ?.modelSelectionByProvider.codex,
    ).toEqual(currentSelection);
  });

  it("restores sticky options for the same provider and model", () => {
    const store = useComposerDraftStore.getState();
    const threadId = ThreadId.makeUnsafe("thread-sticky-same-model");
    const stickySelection = modelSelection("codex", "gpt-5.4", {
      reasoningEffort: "xhigh",
    });
    store.setStickyModelSelection(stickySelection);
    store.setModelSelection(scopeLocalThread(threadId), modelSelection("codex", "gpt-5.4"));

    store.applyStickyState(scopeLocalThread(threadId));

    expect(
      useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(threadId)]
        ?.modelSelectionByProvider.codex,
    ).toEqual(stickySelection);
  });

  it("remembers a Claude context window under its current field name", () => {
    const store = useComposerDraftStore.getState();

    store.setStickyModelSelection(
      modelSelection("claudeAgent", "claude-opus-4-6", { contextWindow: "1m" }),
    );

    expect(useComposerDraftStore.getState().stickyModelSelectionByProvider.claudeAgent).toEqual(
      modelSelection("claudeAgent", "claude-opus-4-6", { autoCompactWindow: "1m" }),
    );
  });

  it("starts new chats with the context window chosen last", () => {
    const store = useComposerDraftStore.getState();
    const threadId = ThreadId.makeUnsafe("thread-sticky-auto-compact-window");

    store.setProviderModelOptions(
      scopeLocalThread(threadId),
      "claudeAgent",
      { effort: "xhigh", autoCompactWindow: "1m" },
      { persistSticky: true, model: "claude-opus-4-7" },
    );

    expect(
      useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(threadId)]
        ?.modelSelectionByProvider.claudeAgent?.options,
    ).toEqual({ effort: "xhigh", autoCompactWindow: "1m" });

    const nextThread = scopeLocalThread(ThreadId.makeUnsafe("thread-after-window-choice"));
    const selectionOfNextChat = () =>
      useComposerDraftStore.getState().draftsByThreadId[nextThread]?.modelSelectionByProvider
        .claudeAgent;
    store.applyStickyState(nextThread);
    expect(selectionOfNextChat()?.options).toEqual({ effort: "xhigh", autoCompactWindow: "1m" });

    // Settings pin a model and effort, but no window.
    store.applyStickyState(
      nextThread,
      modelSelection("claudeAgent", "claude-opus-4-7", { effort: "low" }),
    );
    expect(selectionOfNextChat()?.options).toEqual({ effort: "low", autoCompactWindow: "1m" });
  });

  it("does not carry a context window over to another pinned model", () => {
    const store = useComposerDraftStore.getState();
    const threadId = scopeLocalThread(ThreadId.makeUnsafe("thread-pinned-other-model"));
    store.setStickyModelSelection(modelSelection("codex", "gpt-6-luna", { contextWindow: "872k" }));
    const pinned = modelSelection("codex", "gpt-5.4", { reasoningEffort: "high" });
    store.applyStickyState(threadId, pinned);
    expect(
      useComposerDraftStore.getState().draftsByThreadId[threadId]?.modelSelectionByProvider.codex,
    ).toEqual(pinned);
  });

  it("persists Claude context window changes through sticky provider options", () => {
    const store = useComposerDraftStore.getState();
    const threadId = ThreadId.makeUnsafe("thread-sticky-context-window");

    store.setProviderModelOptions(
      scopeLocalThread(threadId),
      "claudeAgent",
      { effort: "xhigh", contextWindow: "1m" },
      { persistSticky: true, model: "claude-opus-4-7" },
    );

    const state = useComposerDraftStore.getState();
    // The thread keeps its own choice and migrates the legacy field name.
    expect(
      state.draftsByThreadId[scopeLocalThread(threadId)]?.modelSelectionByProvider.claudeAgent
        ?.options,
    ).toEqual({
      effort: "xhigh",
      autoCompactWindow: "1m",
    });
    expect(state.stickyModelSelectionByProvider.claudeAgent).toEqual(
      modelSelection("claudeAgent", "claude-opus-4-7", {
        effort: "xhigh",
        autoCompactWindow: "1m",
      }),
    );
  });

  it("keeps a persisted sticky Claude context window during hydration", () => {
    const persistApi = useComposerDraftStore.persist as unknown as {
      getOptions: () => {
        merge: (persistedState: unknown, currentState: unknown) => unknown;
      };
    };
    const merged = persistApi.getOptions().merge(
      {
        draftsByThreadId: {},
        draftThreadsByThreadId: {},
        projectDraftThreadIdByProjectId: {},
        stickyModelSelectionByProvider: {
          claudeAgent: modelSelection("claudeAgent", "claude-opus-4-6", {
            effort: "max",
            contextWindow: "1m",
          }),
        },
        stickyActiveProvider: "claudeAgent",
      },
      useComposerDraftStore.getState(),
    ) as {
      stickyModelSelectionByProvider: Partial<Record<ModelSelection["provider"], ModelSelection>>;
    };

    expect(merged.stickyModelSelectionByProvider.claudeAgent).toEqual(
      modelSelection("claudeAgent", "claude-opus-4-6", {
        effort: "max",
        autoCompactWindow: "1m",
      }),
    );
  });
});

describe("composerDraftStore provider-scoped option updates", () => {
  const threadId = ThreadId.makeUnsafe("thread-provider");

  beforeEach(() => {
    resetComposerDraftStore();
  });

  it("retains off-provider option memory without changing the active selection", () => {
    const store = useComposerDraftStore.getState();
    store.setModelSelection(
      scopeLocalThread(threadId),
      modelSelection("codex", "gpt-5.3-codex", {
        reasoningEffort: "medium",
      }),
    );
    store.setProviderModelOptions(scopeLocalThread(threadId), "claudeAgent", { effort: "max" });
    const draft = useComposerDraftStore.getState().draftsByThreadId[scopeLocalThread(threadId)];
    expect(draft?.modelSelectionByProvider.codex).toEqual(
      modelSelection("codex", "gpt-5.3-codex", { reasoningEffort: "medium" }),
    );
    expect(draft?.modelSelectionByProvider.claudeAgent?.options).toEqual({ effort: "max" });
    expect(draft?.activeProvider).toBe("codex");
  });
});

describe("resolveDefaultModelSelection", () => {
  it("builds a Claude selection with the pinned effort", () => {
    expect(
      resolveDefaultModelSelection({
        defaultProvider: "claudeAgent",
        defaultModel: "claude-opus-4-6",
        defaultEffort: "high",
      }),
    ).toMatchObject({
      provider: "claudeAgent",
      model: "claude-opus-4-6",
      options: { effort: "high" },
    });
  });

  it("builds a Codex selection with the pinned reasoning effort", () => {
    expect(
      resolveDefaultModelSelection({
        defaultProvider: "codex",
        defaultModel: "gpt-5.4",
        defaultEffort: "high",
      }),
    ).toMatchObject({ provider: "codex", model: "gpt-5.4", options: { reasoningEffort: "high" } });
  });

  it("pins nothing without a model, for other providers, or for a model the provider lacks", () => {
    expect(resolveDefaultModelSelection({ defaultProvider: "claudeAgent" })).toBeNull();
    expect(
      resolveDefaultModelSelection({
        defaultProvider: "opencode",
        defaultModel: "claude-opus-4-6",
      }),
    ).toBeNull();
    expect(
      resolveDefaultModelSelection({ defaultProvider: "codex", defaultModel: "claude-opus-4-6" }),
    ).toBeNull();
  });

  it("uses models and efforts the provider reports before the catalog knows them", () => {
    expect(
      resolveDefaultModelSelection({
        defaultProvider: "codex",
        defaultModel: "gpt-99-nova",
        defaultEffort: "persistent",
      }),
    ).toMatchObject({
      provider: "codex",
      model: "gpt-99-nova",
      options: { reasoningEffort: "persistent" },
    });
    expect(
      resolveDefaultModelSelection({
        defaultProvider: "claudeAgent",
        defaultModel: "claude-opus-99",
        defaultEffort: "auto",
      }),
    ).toMatchObject({ model: "claude-opus-99", options: { effort: "auto" } });
    expect(
      resolveDefaultModelSelection({ defaultProvider: "codex", defaultModel: "claude-opus-99" }),
    ).toBeNull();
  });

  it("drops an effort Claude does not have but keeps the model", () => {
    const selection = resolveDefaultModelSelection({
      defaultProvider: "claudeAgent",
      defaultModel: "claude-opus-4-6",
      defaultEffort: "not-an-effort",
    });
    expect(selection?.model).toBe("claude-opus-4-6");
    expect(selection?.options).toBeUndefined();
  });

  it("starts new chats on Opus 5.5 Auto by default and honors the Last used sentinel", () => {
    const defaults = AppSettingsSchema.makeUnsafe({});
    expect(resolveDefaultModelSelection(defaults)).toMatchObject({
      provider: "claudeAgent",
      model: "claude-opus-5-5",
      options: { effort: "auto" },
    });
    expect(
      resolveDefaultModelSelection({ ...defaults, defaultModel: LAST_USED_MODEL_VALUE }),
    ).toBeNull();
    expect(
      resolveDefaultModelSelection({ ...defaults, defaultEffort: MODEL_DEFAULT_EFFORT_VALUE })
        ?.options,
    ).toBeUndefined();
  });
});
