import { ProjectId, type FlowSpec, type ModelSelection } from "@saint/contracts";
import { Effect } from "effect";
import { describe, expect, it, vi } from "vitest";

import type { LedgerShape } from "../ledger/Services/Ledger.ts";
import { applyTemplateNodeModels, handleFlowRpc } from "./flowRpc.ts";
import { FLOW_TEMPLATES } from "./flowTemplates.ts";
import type { FlowServiceShape } from "./Services/FlowService.ts";

describe("flowRpc per-agent model selection", () => {
  it("applies per-node model overrides onto a built template spec", () => {
    const baseSpec = FLOW_TEMPLATES[0]!.build({ goal: "Build todo app" });
    const next = applyTemplateNodeModels(baseSpec, {
      architect: {
        provider: "claudeAgent",
        model: "claude-opus-4-6",
      },
      coder: {
        provider: "codex",
        instanceId: "codex-work",
        model: "gpt-5.4",
        options: { reasoningEffort: "high" },
      },
      qa: {
        provider: "codex",
        instanceId: "codex",
        model: "gpt-5.4-mini",
      },
    });

    const architect = next.nodes.find((node) => node.id === "architect")!;
    const coder = next.nodes.find((node) => node.id === "coder")!;
    const qa = next.nodes.find((node) => node.id === "qa")!;
    const reviewer = next.nodes.find((node) => node.id === "reviewer")!;

    expect(architect.provider).toBe("claudeAgent");
    expect(architect.model).toBe("claude-opus-4-6");
    expect(architect.instanceId).toBeUndefined();

    expect(coder.provider).toBe("codex");
    expect(coder.instanceId).toBe("codex-work");
    expect(coder.model).toBe("gpt-5.4");
    expect(coder.options).toEqual({ reasoningEffort: "high" });

    // Default provider instance id is omitted to keep specs concise.
    expect(qa.provider).toBe("codex");
    expect(qa.instanceId).toBeUndefined();
    expect(qa.model).toBe("gpt-5.4-mini");

    // Unmentioned nodes keep inheriting the run's default model.
    expect(reviewer.provider).toBeUndefined();
    expect(reviewer.model).toBeUndefined();
  });

  it("exposes template node summaries and forwards nodeModels when starting from a template", async () => {
    const startSpy = vi.fn((input: { spec: FlowSpec | string }) => Effect.succeed(input as never));
    const rpc = handleFlowRpc({
      flows: { start: startSpy } as unknown as FlowServiceShape,
      ledger: {} as LedgerShape,
    });

    const { templates } = await Effect.runPromise(rpc.templates());
    const primary = templates.find((template) => template.id === "architect-coder-qa");
    expect(primary?.nodes).toEqual([
      { id: "architect", role: "Architect" },
      { id: "coder", role: "Coder" },
      { id: "qa", role: "QA" },
      { id: "security", role: "Security" },
      { id: "reviewer", role: "Reviewer" },
    ]);

    const defaultSelection: ModelSelection = { provider: "codex", model: "gpt-5.4" };
    await Effect.runPromise(
      rpc.start({
        projectId: ProjectId.makeUnsafe("proj-1"),
        template: "bugfix",
        goal: "Fix crash",
        nodeModels: {
          reproduce: { provider: "claudeAgent", model: "claude-sonnet-4-6" },
        },
        modelSelection: defaultSelection,
        runtimeMode: "auto",
      }),
    );

    expect(startSpy).toHaveBeenCalledTimes(1);
    const passedSpec = startSpy.mock.calls[0]![0].spec as FlowSpec;
    expect(passedSpec.nodes.find((node) => node.id === "reproduce")).toMatchObject({
      provider: "claudeAgent",
      model: "claude-sonnet-4-6",
    });
    expect(passedSpec.nodes.find((node) => node.id === "fix")?.provider).toBeUndefined();
  });
});
