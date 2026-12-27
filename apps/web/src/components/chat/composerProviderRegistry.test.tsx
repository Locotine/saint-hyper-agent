import { type ProviderModelDescriptor, ThreadId } from "@saint/contracts";
import { describe, expect, it, vi } from "vitest";
import { renderToStaticMarkup } from "react-dom/server";
import { getComposerProviderState } from "./composerProviderRegistry";
import { TraitsPicker } from "./TraitsPicker";
import { getComposerTraitSelection } from "./composerTraits";

const OPENCODE_RUNTIME_MODEL_WITH_REASONING: ProviderModelDescriptor = {
  slug: "openai/gpt-5.4",
  name: "GPT-5.4",
  upstreamProviderId: "openai",
  upstreamProviderName: "OpenAI",
  supportedReasoningEfforts: [
    { value: "none" },
    { value: "low" },
    { value: "medium" },
    { value: "high" },
    { value: "xhigh" },
  ],
  defaultReasoningEffort: "medium",
};

const OPENCODE_RUNTIME_MODEL_WITHOUT_DEFAULT: ProviderModelDescriptor = {
  slug: "opencode/gpt-5-nano",
  name: "GPT-5 Nano",
  upstreamProviderId: "opencode",
  upstreamProviderName: "OpenCode",
  supportedReasoningEfforts: [
    { value: "minimal" },
    { value: "low" },
    { value: "medium" },
    { value: "high" },
  ],
};

const ANTIGRAVITY_RUNTIME_GEMINI_WITH_REASONING: ProviderModelDescriptor = {
  slug: "Gemini 3.5 Flash",
  name: "Gemini 3.5 Flash",
  supportedReasoningEfforts: [
    { value: "low", label: "Low" },
    { value: "medium", label: "Medium" },
    { value: "high", label: "High" },
  ],
  defaultReasoningEffort: "medium",
};

const ANTIGRAVITY_RUNTIME_CLAUDE_WITH_SINGLE_EFFORT: ProviderModelDescriptor = {
  slug: "Claude Sonnet 4.6",
  name: "Claude Sonnet 4.6",
  supportedReasoningEfforts: [{ value: "thinking", label: "Thinking" }],
  defaultReasoningEffort: "thinking",
};

describe("getComposerProviderState", () => {
  it("dispatches Antigravity effort separately from its base model", () => {
    const state = getComposerProviderState({
      provider: "antigravity",
      model: "Gemini 3.5 Flash",
      runtimeModel: ANTIGRAVITY_RUNTIME_GEMINI_WITH_REASONING,
      prompt: "",
      modelOptions: { antigravity: { reasoningEffort: "high" } },
    });

    expect(state).toEqual({
      provider: "antigravity",
      promptEffort: "high",
      modelOptionsForDispatch: { reasoningEffort: "high" },
    });
    expect(
      getComposerTraitSelection(
        "antigravity",
        "Gemini 3.5 Flash",
        "",
        { reasoningEffort: "high" },
        ANTIGRAVITY_RUNTIME_GEMINI_WITH_REASONING,
      ).effortLevels.map((effort) => effort.value),
    ).toEqual(["auto", "low", "medium", "high"]);
    expect(
      getComposerProviderState({
        provider: "antigravity",
        model: "Gemini 3.5 Flash",
        runtimeModel: ANTIGRAVITY_RUNTIME_GEMINI_WITH_REASONING,
        prompt: "",
        modelOptions: { antigravity: { reasoningEffort: "auto" } },
      }),
    ).toEqual({
      provider: "antigravity",
      promptEffort: "auto",
      modelOptionsForDispatch: { reasoningEffort: "auto" },
    });
    expect(
      renderToStaticMarkup(
        <TraitsPicker
          provider="antigravity"
          threadId={ThreadId.makeUnsafe("thread-antigravity-effort")}
          model="Gemini 3.5 Flash"
          runtimeModel={ANTIGRAVITY_RUNTIME_GEMINI_WITH_REASONING}
          modelOptions={{ reasoningEffort: "high" }}
          prompt=""
          onPromptChange={vi.fn()}
        />,
      ),
    ).toContain('aria-label="Change effort, context, and speed"');
  });

  it("hides Antigravity effort controls when the selected model has only one effort", () => {
    const selection = getComposerTraitSelection(
      "antigravity",
      "Claude Sonnet 4.6",
      "",
      undefined,
      ANTIGRAVITY_RUNTIME_CLAUDE_WITH_SINGLE_EFFORT,
    );

    expect(selection.effortLevels).toEqual([]);
    expect(
      renderToStaticMarkup(
        <TraitsPicker
          provider="antigravity"
          threadId={ThreadId.makeUnsafe("thread-antigravity-single-effort")}
          model="Claude Sonnet 4.6"
          runtimeModel={ANTIGRAVITY_RUNTIME_CLAUDE_WITH_SINGLE_EFFORT}
          modelOptions={undefined}
          prompt=""
          onPromptChange={vi.fn()}
        />,
      ),
    ).toBe("");
  });

  it("reads only Codex options when other provider effort state is present", () => {
    const state = getComposerProviderState({
      provider: "codex",
      model: "gpt-5.4",
      prompt: "",
      modelOptions: {
        codex: { reasoningEffort: "xhigh" },
      },
    });

    expect(state.modelOptionsForDispatch).toEqual({ reasoningEffort: "xhigh" });
    expect(state.promptEffort).toBe("xhigh");
  });

  it("preserves a stored runtime Codex effort for dispatch before discovery resolves", () => {
    const state = getComposerProviderState({
      provider: "codex",
      model: "gpt-5.6-sol",
      prompt: "",
      modelOptions: {
        codex: {
          reasoningEffort: "ultra",
        },
      },
    });

    expect(state).toEqual({
      provider: "codex",
      promptEffort: "ultra",
      modelOptionsForDispatch: {
        reasoningEffort: "ultra",
      },
    });
  });

  it("rejects an unsupported effort for a known static Codex model before discovery", () => {
    const state = getComposerProviderState({
      provider: "codex",
      model: "gpt-5.4",
      prompt: "",
      modelOptions: {
        codex: {
          reasoningEffort: "ultra",
        },
      },
    });

    expect(state).toEqual({
      provider: "codex",
      promptEffort: null,
      modelOptionsForDispatch: undefined,
    });
  });

  it.each([
    {
      shape: "reports an empty effort list",
      runtimeModel: {
        slug: "gpt-5.4",
        name: "GPT-5.4",
        supportedReasoningEfforts: [],
      },
    },
  ])("falls back to static Codex efforts when runtime metadata $shape", ({ runtimeModel }) => {
    const state = getComposerProviderState({
      provider: "codex",
      model: "gpt-5.4",
      runtimeModel,
      prompt: "",
      modelOptions: {
        codex: {
          reasoningEffort: "xhigh",
        },
      },
    });

    expect(state).toEqual({
      provider: "codex",
      promptEffort: "xhigh",
      modelOptionsForDispatch: {
        reasoningEffort: "xhigh",
      },
    });
  });

  it("drops a stored runtime Codex effort after discovery proves it unsupported", () => {
    const state = getComposerProviderState({
      provider: "codex",
      model: "gpt-5.6-terra",
      runtimeModel: {
        slug: "gpt-5.6-terra",
        name: "GPT-5.6 Terra",
        supportedReasoningEfforts: [
          { value: "low" },
          { value: "medium" },
          { value: "high" },
          { value: "xhigh" },
          { value: "max" },
        ],
        defaultReasoningEffort: "low",
      },
      prompt: "",
      modelOptions: {
        codex: {
          reasoningEffort: "ultra",
        },
      },
    });

    expect(state).toEqual({
      provider: "codex",
      promptEffort: null,
      modelOptionsForDispatch: undefined,
    });
  });

  it("preserves codex fast mode when it is the only active option", () => {
    const state = getComposerProviderState({
      provider: "codex",
      model: "gpt-5.4",
      prompt: "",
      modelOptions: {
        codex: {
          fastMode: true,
        },
      },
    });

    expect(state).toEqual({
      provider: "codex",
      promptEffort: null,
      modelOptionsForDispatch: {
        fastMode: true,
      },
    });
  });

  it.each([{ fastMode: true, expectedOptions: undefined }])(
    "normalizes unsupported Codex fastMode=$fastMode",
    ({ fastMode, expectedOptions }) => {
      const state = getComposerProviderState({
        provider: "codex",
        model: "gpt-5.4-mini",
        runtimeModel: {
          slug: "gpt-5.4-mini",
          name: "GPT-5.4 Mini",
          supportedReasoningEfforts: [{ value: "low" }, { value: "medium" }, { value: "high" }],
          defaultReasoningEffort: "medium",
        },
        prompt: "",
        modelOptions: {
          codex: {
            fastMode,
          },
        },
      });

      expect(state).toEqual({
        provider: "codex",
        promptEffort: null,
        modelOptionsForDispatch: expectedOptions,
      });
    },
  );

  it("preserves explicit Codex Fast off for dispatch while keeping the selected effort label", () => {
    const state = getComposerProviderState({
      provider: "codex",
      model: "gpt-5.4",
      prompt: "",
      modelOptions: {
        codex: {
          reasoningEffort: "high",
          fastMode: false,
        },
      },
    });

    expect(state).toEqual({
      provider: "codex",
      promptEffort: "high",
      modelOptionsForDispatch: { fastMode: false },
    });
  });

  it("tracks Claude ultrathink from the prompt without changing dispatch effort", () => {
    const state = getComposerProviderState({
      provider: "claudeAgent",
      model: "claude-sonnet-4-6",
      prompt: "Ultrathink:\nInvestigate this failure",
      modelOptions: {
        claudeAgent: {
          effort: "medium",
        },
      },
    });

    expect(state).toEqual({
      provider: "claudeAgent",
      promptEffort: "medium",
      modelOptionsForDispatch: {
        effort: "medium",
      },
      composerFrameClassName: "ultrathink-frame",
      modelPickerIconClassName: "ultrathink-chroma",
    });
  });

  it("treats descriptor prompt-injected choices like legacy prompt-controlled efforts", () => {
    const selection = getComposerTraitSelection(
      "claudeAgent",
      "claude-sonnet-4-6",
      "Ultrathink:\nInvestigate this",
      { effort: "ultrathink" },
      {
        slug: "claude-sonnet-4-6",
        name: "Claude Sonnet 4.6",
        optionDescriptors: [
          {
            id: "effort",
            label: "Effort",
            type: "select",
            promptInjectedValues: ["ultrathink"],
            options: [
              { id: "high", label: "High", isDefault: true },
              { id: "ultrathink", label: "Ultrathink" },
            ],
          },
        ],
      },
    );

    expect(selection.promptInjectedValues).toContain("ultrathink");
    expect(selection.effort).toBe("high");
    expect(selection.ultrathinkPromptControlled).toBe(true);
  });

  it("strips Claude fast mode even when passed as the only stored option", () => {
    const state = getComposerProviderState({
      provider: "claudeAgent",
      model: "claude-opus-4-6",
      prompt: "",
      modelOptions: {
        claudeAgent: {
          fastMode: true,
        },
      },
    });

    expect(state).toEqual({
      provider: "claudeAgent",
      promptEffort: null,
      modelOptionsForDispatch: undefined,
    });
  });

  it("does not render a traits picker for OpenCode models without exposed controls", () => {
    const threadId = ThreadId.makeUnsafe("thread-opencode-traits-hidden");

    const picker = renderToStaticMarkup(
      <TraitsPicker
        provider="opencode"
        threadId={threadId}
        model="openrouter/gpt-oss-120b:free"
        modelOptions={undefined}
        prompt=""
        includeFastMode={false}
        onPromptChange={vi.fn()}
      />,
    );

    expect(picker).toBe("");
  });

  it("keeps OpenCode runtime thinking selections on the variant field", () => {
    const state = getComposerProviderState({
      provider: "opencode",
      model: "openai/gpt-5.4",
      runtimeModel: OPENCODE_RUNTIME_MODEL_WITH_REASONING,
      prompt: "",
      modelOptions: {
        opencode: {
          variant: "xhigh",
        },
      },
    });

    expect(state).toEqual({
      provider: "opencode",
      promptEffort: "xhigh",
      modelOptionsForDispatch: {
        variant: "xhigh",
      },
    });
  });

  it("uses the runtime default thinking level for OpenCode trigger state", () => {
    const state = getComposerProviderState({
      provider: "opencode",
      model: "openai/gpt-5.4",
      runtimeModel: OPENCODE_RUNTIME_MODEL_WITH_REASONING,
      prompt: "",
      modelOptions: undefined,
    });

    expect(state).toEqual({
      provider: "opencode",
      promptEffort: "medium",
      modelOptionsForDispatch: undefined,
    });
  });

  it("falls back to the first OpenCode runtime variant when metadata omits a default", () => {
    const state = getComposerProviderState({
      provider: "opencode",
      model: "opencode/gpt-5-nano",
      runtimeModel: OPENCODE_RUNTIME_MODEL_WITHOUT_DEFAULT,
      prompt: "",
      modelOptions: undefined,
    });

    expect(state).toEqual({
      provider: "opencode",
      promptEffort: "minimal",
      modelOptionsForDispatch: undefined,
    });
  });
});

describe("CLI-discovered Claude dispatch", () => {
  const runtimeModel: ProviderModelDescriptor = {
    slug: "runtime-fixture-model",
    name: "Runtime fixture",
    supportsThinkingToggle: false,
    supportsFastMode: false,
    supportedReasoningEfforts: [{ value: "default" }, { value: "low" }, { value: "max" }],
    defaultReasoningEffort: "default",
  };
  it("preserves an explicit native effort for a model absent from the static catalog", () => {
    expect(
      getComposerProviderState({
        provider: "claudeAgent",
        model: "runtime-fixture-model",
        prompt: "",
        runtimeModel,
        modelOptions: { claudeAgent: { effort: "max", thinking: false, fastMode: true } },
      }).modelOptionsForDispatch,
    ).toEqual({ effort: "max" });
    expect(
      getComposerProviderState({
        provider: "claudeAgent",
        model: "runtime-fixture-model",
        prompt: "",
        runtimeModel,
        modelOptions: { claudeAgent: {} },
      }).modelOptionsForDispatch,
    ).toBeUndefined();
  });
  it("honors an explicit empty CLI ladder instead of restoring the static one", () => {
    const selection = getComposerTraitSelection("claudeAgent", "claude-opus-4-8", "", undefined, {
      ...runtimeModel,
      slug: "claude-opus-4-8",
      supportedReasoningEfforts: [],
    });
    expect(selection.effortLevels).toEqual([]);
  });

  it.each(["codex", "opencode"] as const)("dispatches a chosen %s context window", (provider) => {
    const dispatched = (contextWindow: string, contextWindows = ["200k", "272k", "872k"]) =>
      getComposerProviderState({
        provider,
        model: "runtime-fixture-model",
        prompt: "",
        runtimeModel: {
          slug: "runtime-fixture-model",
          name: "Fixture",
          supportedReasoningEfforts: [{ value: "high" }],
          contextWindowOptions: contextWindows.map((value) => ({
            value,
            label: value,
            ...(value === "272k" ? { isDefault: true } : {}),
          })),
        },
        modelOptions: { [provider]: { contextWindow } },
      }).modelOptionsForDispatch;
    expect(dispatched("872k")).toEqual({ contextWindow: "872k" });
    expect(dispatched("272k")).toBeUndefined();
    // Kept from a model with a larger window.
    expect(dispatched("872k", ["200k", "272k"])).toBeUndefined();
  });

  it("preserves explicit Auto effort for Claude and Codex dispatch", () => {
    const claudeState = getComposerProviderState({
      provider: "claudeAgent",
      model: "claude-sonnet-4-6",
      prompt: "",
      modelOptions: { claudeAgent: { effort: "auto" } },
    });
    expect(claudeState.promptEffort).toBe("auto");
    expect(claudeState.modelOptionsForDispatch).toEqual({ effort: "auto" });

    const codexState = getComposerProviderState({
      provider: "codex",
      model: "gpt-5.5",
      prompt: "",
      modelOptions: { codex: { reasoningEffort: "auto" } },
    });
    expect(codexState.promptEffort).toBe("auto");
    expect(codexState.modelOptionsForDispatch).toEqual({ reasoningEffort: "auto" });
  });
});
