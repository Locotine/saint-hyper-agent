import { ProjectId, ThreadId } from "@saint/contracts";
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { Thread } from "~/types";

const api = vi.hoisted(() => ({
  orchestration: { dispatchCommand: vi.fn(async () => ({ sequence: 1 })) },
  stats: { getProviderContributions: vi.fn() },
  provider: { getMcpStatus: vi.fn() },
}));
const fetchQuery = vi.hoisted(() => vi.fn());
const toast = vi.hoisted(() => vi.fn());
vi.mock("~/hosts/hostScope", () => ({ apiFor: () => api, useHostId: () => "local" }));
vi.mock("@tanstack/react-query", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tanstack/react-query")>()),
  useQueryClient: () => ({ fetchQuery }),
}));
vi.mock("../ui/toast", () => ({ toastManager: { add: toast } }));

import { useAppHandledSlashCommands } from "./useAppHandledSlashCommands";

afterEach(() => {
  vi.clearAllMocks();
});

const THREAD = {
  id: ThreadId.makeUnsafe("thread-a"),
  projectId: ProjectId.makeUnsafe("project-a"),
  modelSelection: {
    provider: "antigravity",
    model: "model-a",
    options: { reasoningEffort: "high" },
  },
  runtimeMode: "full-access",
  interactionMode: "default",
  envMode: "local",
  branch: null,
  worktreePath: null,
} as unknown as Thread;

function handler(provider: "antigravity" | "claudeAgent", isServerThread = true) {
  const clearComposerSlashDraft = vi.fn();
  let handle!: ReturnType<typeof useAppHandledSlashCommands>;
  function Probe() {
    handle = useAppHandledSlashCommands({
      activeThread: THREAD,
      isServerThread,
      provider,
      providerInstanceId: undefined,
      contextWindow: null,
      modelLabel: "Model A",
      clearComposerSlashDraft,
    });
    return null;
  }
  renderToStaticMarkup(<Probe />);
  return { handle, clearComposerSlashDraft };
}

function appendedActivity() {
  const calls = api.orchestration.dispatchCommand.mock.calls as unknown as Array<
    [{ type: string; activity: { kind: string; turnId: null; payload: Record<string, unknown> } }]
  >;
  expect(calls).toHaveLength(1);
  expect(calls[0]![0].type).toBe("thread.activity.append");
  return calls[0]![0].activity;
}

describe("useAppHandledSlashCommands", () => {
  it("answers Antigravity's /usage in the app and stores the card instead of starting a turn", async () => {
    fetchQuery.mockResolvedValue([
      {
        provider: "antigravity",
        updatedAt: "2026-12-04T05:00:00.000Z",
        limits: [{ window: "Weekly", usedPercent: 98, windowDurationMins: 10_080 }],
        usageLines: [{ label: "Credits", value: "0" }],
        source: "test",
        status: "ok",
      },
    ]);
    api.stats.getProviderContributions.mockResolvedValue({
      generatedAt: "2026-12-04T05:00:00.000Z",
      provider: "antigravity",
      windows: [],
    });
    const { handle, clearComposerSlashDraft } = handler("antigravity");
    await expect(handle("/usage")).resolves.toBe(true);
    expect(clearComposerSlashDraft).toHaveBeenCalled();
    const activity = appendedActivity();
    expect(activity.kind).toBe("saint.slash-command.result");
    expect(activity.turnId).toBeNull();
    expect(activity.payload).toMatchObject({
      command: "usage",
      provider: "antigravity",
      usage: { rows: [{ label: "Weekly", remainingPercent: 2 }], contributions: [] },
    });
    expect(api.stats.getProviderContributions).toHaveBeenCalledWith(
      expect.objectContaining({ provider: "antigravity" }),
    );
  });

  it("lists the session's MCP servers for /mcp", async () => {
    api.provider.getMcpStatus.mockResolvedValue({
      supported: true,
      live: true,
      servers: [{ name: "saint", status: "configured", scope: "saint", transport: "http" }],
    });
    const { handle } = handler("antigravity");
    await expect(handle("/mcp")).resolves.toBe(true);
    expect(appendedActivity().payload).toMatchObject({
      command: "mcp",
      mcp: { live: true, servers: [{ name: "saint", status: "configured" }] },
    });
  });

  it("leaves other providers and ordinary text to the normal send", async () => {
    await expect(handler("claudeAgent").handle("/usage")).resolves.toBe(false);
    await expect(handler("antigravity").handle("why is /usage slow?")).resolves.toBe(false);
    await expect(handler("antigravity").handle("/goal ship it")).resolves.toBe(false);
    expect(api.orchestration.dispatchCommand).not.toHaveBeenCalled();
  });

  it("keeps a draft chat's command out of the model until the chat exists", async () => {
    await expect(handler("antigravity", false).handle("/usage")).resolves.toBe(true);
    expect(api.orchestration.dispatchCommand).not.toHaveBeenCalled();
    expect(toast).toHaveBeenCalled();
  });
});
