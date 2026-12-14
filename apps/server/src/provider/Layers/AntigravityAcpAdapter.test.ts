import * as NodeServices from "@effect/platform-node/NodeServices";
import type * as Acp from "@agentclientprotocol/sdk";
import { type ProviderRuntimeEvent, ThreadId, TurnId } from "@saint/contracts";
import { Deferred, Effect, Fiber, Layer, Option, Queue, Stream } from "effect";
import { describe, expect, it } from "vitest";
import * as nodeFs from "node:fs/promises";
import * as nodeOs from "node:os";
import * as nodePath from "node:path";
import { collectSubagentProviderThreadIds } from "@saint/shared/subagents";

import { SAINT_HARNESS_POLICY_MARKER } from "../../agentGateway/harnessPolicy.ts";
import { ServerConfig } from "../../config.ts";
import type { AcpParsedSessionEvent } from "../acp/AcpRuntimeModel.ts";
import type { AcpSessionRuntimeShape } from "../acp/AcpSessionRuntime.ts";
import { buildAntigravityAcpSpawnInput } from "../acp/AntigravityAcpSupport.ts";
import { makeFakeAcpSessionRuntime } from "../acp/testing/fakeAcpSessionRuntime.ts";
import { ProviderAdapterValidationError } from "../Errors.ts";
import { AntigravityAdapter } from "../Services/AntigravityAdapter.ts";
import {
  extractAntigravityAskQuestionToolQuestions,
  extractAntigravityPlanArtifactMarkdown,
  extractAntigravityResumeSessionId,
  extractAntigravityUpdateStepsPlan,
  isAntigravityBackgroundCommandToolCall,
  isAntigravityNestedTaskToolCall,
  isRenderableAntigravityAssistantDelta,
  makeAntigravityAcpAdapterLive,
  scopeAntigravityRuntimeItemIdForTurn,
  shouldIgnoreAntigravityInterrupt,
  takeAntigravitySaintHarnessPolicyTextPart,
} from "./AntigravityAcpAdapter.ts";

const TEST_SERVER_CONFIG = {
  cwd: "/tmp/workspace",
  homeDir: "/tmp/home",
  attachmentsDir: "/tmp/attachments",
  logProviderEvents: false,
} as unknown as ServerConfig["Service"];

const SAMPLE_CONFIG_OPTIONS: ReadonlyArray<Acp.SessionConfigOption> = [
  {
    id: "model",
    name: "Model",
    category: "model",
    type: "select",
    currentValue: "gemini-4-argon",
    options: [
      { value: "gemini-4-argon", name: "Gemini 4 Argon" },
      { value: "gemini-3.8-flash", name: "Gemini 3.8 Flash" },
      { value: "claude-sonnet-4-6", name: "Claude Sonnet 4.6 (Thinking)" },
    ],
  },
  {
    id: "thought_level",
    name: "Thought Level",
    category: "thought_level",
    type: "select",
    currentValue: "medium",
    options: [
      { value: "low", name: "Low" },
      { value: "medium", name: "Medium" },
      { value: "high", name: "High" },
    ],
  },
  {
    id: "mode",
    name: "Permission Mode",
    category: "mode",
    type: "select",
    currentValue: "default",
    options: [
      { value: "default", name: "Default" },
      { value: "auto", name: "Auto" },
      { value: "plan", name: "Plan" },
    ],
  },
];

describe("AntigravityAcpAdapter helpers", () => {
  it("delivers private scoped harness policy once per session", () => {
    const state: { harnessPolicyDelivered?: boolean; workspaceWrite?: boolean } = {
      workspaceWrite: true,
    };
    const first = takeAntigravitySaintHarnessPolicyTextPart(state, true)?.text ?? "";
    expect(first).toContain(SAINT_HARNESS_POLICY_MARKER);
    expect(first).toContain("saint_repo_map");
    expect(first).toContain("saint_patch_lines");
    expect(takeAntigravitySaintHarnessPolicyTextPart(state, true)).toBeNull();
  });

  it("extracts resume session id from print-mode strings and object cursors", () => {
    expect(extractAntigravityResumeSessionId("conv-print-123")).toBe("conv-print-123");
    expect(extractAntigravityResumeSessionId({ conversationId: "conv-obj-456" })).toBe(
      "conv-obj-456",
    );
    expect(extractAntigravityResumeSessionId({ sessionId: "sess-789" })).toBe("sess-789");
    expect(extractAntigravityResumeSessionId("")).toBeUndefined();
    expect(extractAntigravityResumeSessionId(null)).toBeUndefined();
  });

  it("identifies subagent and background command tool calls for extended idle budgets", () => {
    expect(
      isAntigravityNestedTaskToolCall({
        toolCallId: "sub-1",
        kind: "agent",
        data: { toolCallId: "sub-1", tool: "task" },
      }),
    ).toBe(true);
    expect(
      isAntigravityBackgroundCommandToolCall({
        toolCallId: "cmd-1",
        kind: "execute",
        data: {
          toolCallId: "cmd-1",
          rawInput: { CommandLine: "sleep 5", WaitMsBeforeAsync: 500 },
        },
      }),
    ).toBe(true);
    expect(
      isRenderableAntigravityAssistantDelta({
        streamKind: "assistant_text",
        text: "hello",
      }),
    ).toBe(true);
    expect(
      isRenderableAntigravityAssistantDelta({
        streamKind: "reasoning_text",
        text: "thinking",
      }),
    ).toBe(false);
    expect(scopeAntigravityRuntimeItemIdForTurn(TurnId.makeUnsafe("turn-1"), "item-1")).toBe(
      "antigravity:turn-1:item-1",
    );
    expect(
      shouldIgnoreAntigravityInterrupt(
        TurnId.makeUnsafe("turn-stale"),
        TurnId.makeUnsafe("turn-1"),
      ),
    ).toBe(true);
    expect(
      shouldIgnoreAntigravityInterrupt(TurnId.makeUnsafe("turn-pending"), undefined, true),
    ).toBe(false);
  });
});

describe("AntigravityAcpAdapter session lifecycle", () => {
  it("keeps one long-lived ACP session across turns, switches models in-session, and survives cancel", async () => {
    let runtimeCreations = 0;
    const configOptionCalls: Array<{ configId: string; value: string | boolean }> = [];
    const modeCalls: string[] = [];
    let currentConfigOptions = [...SAMPLE_CONFIG_OPTIONS];
    let currentModeId = "default";
    let cancelSignal: Deferred.Deferred<void> | undefined;

    const eventQueue = await Effect.runPromise(Queue.unbounded<AcpParsedSessionEvent>());
    let enqueuedCount = 0;
    const emitAcpEvent = (event: AcpParsedSessionEvent) =>
      Effect.gen(function* () {
        enqueuedCount += 1;
        yield* Queue.offer(eventQueue, event);
      });

    const mockRuntime: AcpSessionRuntimeShape = {
      handleRequestPermission: () => Effect.void,
      handleElicitation: () => Effect.void,
      handleReadTextFile: () => Effect.void,
      handleWriteTextFile: () => Effect.void,
      handleCreateTerminal: () => Effect.void,
      handleTerminalOutput: () => Effect.void,
      handleTerminalWaitForExit: () => Effect.void,
      handleTerminalKill: () => Effect.void,
      handleTerminalRelease: () => Effect.void,
      handleSessionUpdate: () => Effect.void,
      handleElicitationComplete: () => Effect.void,
      handleExtRequest: () => Effect.void,
      handleExtNotification: () => Effect.void,
      start: () =>
        Effect.succeed({
          sessionId: "conv-legacy-123",
          initializeResult: { protocolVersion: 1 },
          sessionSetupResult: {
            sessionId: "conv-legacy-123",
            configOptions: [...currentConfigOptions],
          },
          modelConfigId: "model",
          sessionSetupMethod: "resume" as const,
        }),
      prompt: ({ prompt }) =>
        Effect.gen(function* () {
          const textBlocks = prompt
            .filter(
              (block): block is Extract<Acp.ContentBlock, { type: "text" }> =>
                block.type === "text",
            )
            .map((block) => block.text)
            .join("\n");
          if (textBlocks.includes("WAIT_FOR_CANCEL")) {
            cancelSignal = yield* Deferred.make<void>();
            yield* Deferred.await(cancelSignal);
            return { stopReason: "cancelled" as const };
          }
          yield* emitAcpEvent({
            _tag: "ContentDelta",
            itemId: "thought-1",
            text: "Thinking...",
            streamKind: "reasoning_text",
            rawPayload: {},
          });
          yield* emitAcpEvent({
            _tag: "ToolCallUpdated",
            toolCall: {
              toolCallId: "subagent-1",
              kind: "agent",
              title: "Research Helper",
              status: "inProgress",
              data: {
                toolCallId: "subagent-1",
                kind: "agent",
                tool: "task",
                prompt: "Check files",
                rawInput: { Role: "Research Helper", Prompt: "Check files" },
              },
            },
            rawPayload: {},
          });
          yield* emitAcpEvent({
            _tag: "ToolCallUpdated",
            toolCall: {
              toolCallId: "subagent-1",
              kind: "agent",
              title: "Research Helper",
              status: "completed",
              data: {
                toolCallId: "subagent-1",
                kind: "agent",
                tool: "task",
                prompt: "Check files",
              },
            },
            rawPayload: {},
          });
          yield* emitAcpEvent({
            _tag: "ContentDelta",
            itemId: "msg-1",
            text: "Hello from ACP",
            streamKind: "assistant_text",
            rawPayload: {},
          });
          yield* emitAcpEvent({
            _tag: "AssistantItemCompleted",
            itemId: "msg-1",
          });
          return {
            stopReason: "end_turn" as const,
            usage: {
              inputTokens: 500,
              cachedReadTokens: 100,
              cachedWriteTokens: 0,
              outputTokens: 80,
              thoughtTokens: 20,
              totalTokens: 700,
            },
          };
        }),
      cancel: Effect.gen(function* () {
        if (cancelSignal) {
          yield* Deferred.succeed(cancelSignal, undefined);
        }
      }),
      setMode: (modeId) =>
        Effect.sync(() => {
          currentModeId = modeId;
          modeCalls.push(modeId);
          return {};
        }),
      setModel: () => Effect.void,
      setConfigOption: (configId, value) =>
        Effect.sync(() => {
          configOptionCalls.push({ configId, value });
          currentConfigOptions = currentConfigOptions.map((opt) =>
            opt.id === configId && opt.type === "select" && typeof value === "string"
              ? { ...opt, currentValue: value }
              : opt,
          );
          if (configId === "model" && value === "claude-sonnet-4-6") {
            currentConfigOptions = currentConfigOptions.filter((opt) => opt.id !== "thought_level");
          }
          return { configOptions: [...currentConfigOptions] };
        }),
      getEvents: () => Stream.fromQueue(eventQueue),
      getAvailableCommands: Effect.succeed([
        { name: "help", description: "Show help", input: { hint: "[topic]" } },
      ]),
      getConfigOptions: Effect.sync(() => [...currentConfigOptions]),
      getModeState: Effect.sync(() => ({
        currentModeId,
        availableModes: [
          { id: "default", name: "Default" },
          { id: "auto", name: "Auto" },
          { id: "plan", name: "Plan" },
        ],
      })),
      sessionUpdatesEnqueuedCount: Effect.sync(() => enqueuedCount),
      awaitLoadReplayReady: Effect.void,
      awaitExit: Effect.never,
      supportsSessionFork: Effect.succeed(false),
      supportsSessionRecovery: Effect.succeed(true),
      getSessionEpoch: () =>
        Effect.succeed({ generation: 1, activeSessionId: Option.some("conv-legacy-123") }),
      getPendingSessionNotificationCount: () => Effect.succeed(0),
      forkSession: () =>
        Effect.die("forkSession should not be called when supportsSessionFork is false"),
      closeSession: () => Effect.void,
      request: () => Effect.die("unexpected request"),
      notify: () => Effect.void,
    };

    const testLayer = makeAntigravityAcpAdapterLive({
      makeRuntime: (input) =>
        Effect.sync(() => {
          runtimeCreations += 1;
          expect(input.resumeSessionId).toBe("conv-legacy-123");
          return mockRuntime;
        }),
    }).pipe(
      Layer.provideMerge(Layer.succeed(ServerConfig, TEST_SERVER_CONFIG)),
      Layer.provideMerge(NodeServices.layer),
    );

    const threadId = ThreadId.makeUnsafe("thread-acp-1");

    await Effect.runPromise(
      Effect.gen(function* () {
        const adapter = yield* AntigravityAdapter;
        const collectedEvents: ProviderRuntimeEvent[] = [];
        const collectorFiber = yield* Stream.runForEach(adapter.streamEvents, (event) =>
          Effect.sync(() => {
            collectedEvents.push(event);
          }),
        ).pipe(Effect.forkScoped);

        // Starts session with print-mode string resumeCursor and default model
        const session = yield* adapter.startSession({
          threadId,
          provider: "antigravity",
          runtimeMode: "full-access",
          cwd: "/tmp/workspace",
          resumeCursor: "conv-legacy-123",
          modelSelection: {
            provider: "antigravity",
            model: "Gemini 3.5 Flash",
          },
        });
        expect(session.resumeCursor).toBe("conv-legacy-123");
        expect(session.model).toBe("Gemini 3.8 Flash");
        expect(runtimeCreations).toBe(1);

        // Turn 1: streams thinking, subagent task, assistant text, and usage
        const turn1 = yield* adapter.sendTurn({
          threadId,
          input: "Run turn 1",
        });
        expect(turn1.resumeCursor).toBe("conv-legacy-123");

        // Wait for turn 1 to complete
        while (
          !collectedEvents.some(
            (event) => event.type === "turn.completed" && event.turnId === turn1.turnId,
          )
        ) {
          yield* Effect.sleep(10);
        }

        // Turn 2: cancel mid-turn and verify process stays alive
        const turn2 = yield* adapter.sendTurn({
          threadId,
          input: "WAIT_FOR_CANCEL",
        });
        while (!cancelSignal) {
          yield* Effect.sleep(5);
        }
        yield* adapter.interruptTurn(threadId, turn2.turnId);
        while (
          !collectedEvents.some(
            (event) => event.type === "turn.completed" && event.turnId === turn2.turnId,
          )
        ) {
          yield* Effect.sleep(10);
        }
        const turn2Completed = collectedEvents.find(
          (event) => event.type === "turn.completed" && event.turnId === turn2.turnId,
        );
        expect(turn2Completed?.payload).toMatchObject({
          state: "cancelled",
          stopReason: "cancelled",
        });
        expect(yield* adapter.hasSession(threadId)).toBe(true);

        // Turn 3: switch model in-session to Claude Sonnet 4.6 on the SAME runtime
        const turn3 = yield* adapter.sendTurn({
          threadId,
          input: "Run turn 3 after cancel",
          modelSelection: {
            provider: "antigravity",
            model: "Claude Sonnet 4.6",
          },
          interactionMode: "plan",
        });
        while (
          !collectedEvents.some(
            (event) => event.type === "turn.completed" && event.turnId === turn3.turnId,
          )
        ) {
          yield* Effect.sleep(10);
        }

        expect(runtimeCreations).toBe(1);
        expect(configOptionCalls).toContainEqual({
          configId: "model",
          value: "gemini-3.8-flash",
        });
        expect(configOptionCalls).toContainEqual({
          configId: "model",
          value: "claude-sonnet-4-6",
        });
        expect(modeCalls).toContain("plan");

        expect(collectedEvents.some((e) => e.type === "task.started")).toBe(true);
        expect(collectedEvents.some((e) => e.type === "task.completed")).toBe(true);
        expect(collectedEvents.some((e) => e.type === "thread.token-usage.updated")).toBe(true);

        const commands = yield* adapter.listCommands!({
          provider: "antigravity",
          cwd: "/tmp/workspace",
          threadId,
        });
        expect(commands.commands).toEqual([
          { name: "help", description: "Show help", argumentHint: "[topic]" },
        ]);

        yield* Fiber.interrupt(collectorFiber);
      }).pipe(Effect.scoped, Effect.provide(testLayer)),
    );
  });

  it("closes discovery session, caches slash commands, and resolves fallback binary path when omitted", async () => {
    let closeCalls = 0;
    let commandReads = 0;
    const seenSettings: Array<{ binaryPath?: string | undefined }> = [];
    const baseRuntime = makeFakeAcpSessionRuntime();
    const discoveryRuntime: AcpSessionRuntimeShape = {
      ...baseRuntime,
      start: () =>
        Effect.succeed({
          sessionId: "disc-1",
          initializeResult: {
            protocolVersion: 1,
            agentCapabilities: { sessionCapabilities: { close: {} } },
          } as Acp.InitializeResponse,
          sessionSetupResult: {
            sessionId: "disc-1",
            models: {
              currentModelId: "gemini-4-hydrogen-medium",
              availableModels: [
                { modelId: "gemini-4-hydrogen-low", name: "Gemini 4 Hydrogen (Low)" },
                { modelId: "gemini-4-hydrogen-xhigh", name: "Gemini 4 Hydrogen (XHigh)" },
              ],
            },
          } as Acp.NewSessionResponse,
          modelConfigId: "model",
          sessionSetupMethod: "new",
        }),
      getConfigOptions: Effect.succeed([
        {
          id: "model",
          name: "Model",
          category: "model",
          type: "select",
          currentValue: "gemini-4-hydrogen",
          options: [{ value: "gemini-4-hydrogen", name: "Gemini 4 Hydrogen" }],
        },
      ]),
      // Simulates `agy acp` emitting `available_commands_update` shortly after `session/new` returns.
      getAvailableCommands: Effect.sync(() => {
        commandReads += 1;
        return commandReads >= 2 ? [{ name: "swarm", description: "Run a swarm" }] : [];
      }),
      closeSession: () =>
        Effect.sync(() => {
          closeCalls += 1;
        }),
    };

    const spawnWithoutOverride = buildAntigravityAcpSpawnInput(undefined, "/tmp/workspace", {
      PATH: "/nonexistent-bin",
      HOME: "/tmp/nonexistent-home",
    });
    expect(spawnWithoutOverride.command).toBe("agy");

    const testLayer = makeAntigravityAcpAdapterLive({
      makeRuntime: (input) =>
        Effect.sync(() => {
          seenSettings.push({ binaryPath: input.antigravitySettings?.binaryPath });
          return discoveryRuntime;
        }),
    }).pipe(
      Layer.provideMerge(Layer.succeed(ServerConfig, TEST_SERVER_CONFIG)),
      Layer.provideMerge(NodeServices.layer),
    );

    await Effect.runPromise(
      Effect.gen(function* () {
        const adapter = yield* AntigravityAdapter;
        const modelsResult = yield* adapter.listModels!({
          provider: "antigravity",
          binaryPath: "   ",
        });
        expect(seenSettings).toEqual([{ binaryPath: undefined }]);
        expect(closeCalls).toBe(1);
        expect(modelsResult.models[0]?.supportedReasoningEfforts).toEqual([
          { value: "low", label: "Low" },
          { value: "xhigh", label: "XHigh" },
        ]);

        const commandsResult = yield* adapter.listCommands!({
          provider: "antigravity",
          cwd: "/tmp/workspace",
        });
        expect(commandsResult.cached).toBe(true);
        expect(commandsResult.commands).toEqual([{ name: "swarm", description: "Run a swarm" }]);
        expect(seenSettings).toHaveLength(1);

        // A cache miss (another binary, a server restart, or expiry) runs discovery
        // for that binary instead of reusing another key's commands or returning nothing.
        const differentBinaryCommands = yield* adapter.listCommands!({
          provider: "antigravity",
          cwd: "/tmp/workspace",
          binaryPath: "/custom/bin/agy",
        });
        expect(seenSettings).toEqual([
          { binaryPath: undefined },
          { binaryPath: "/custom/bin/agy" },
        ]);
        expect(differentBinaryCommands.cached).toBe(false);
        expect(differentBinaryCommands.commands).toEqual([
          { name: "swarm", description: "Run a swarm" },
        ]);

        const differentEnvCommands = yield* adapter.listCommands!({
          provider: "antigravity",
          cwd: "/tmp/workspace",
          environment: { HOME: "/tmp/other-home" },
        });
        expect(seenSettings).toHaveLength(3);
        expect(differentEnvCommands.cached).toBe(false);

        const repeatedEnvCommands = yield* adapter.listCommands!({
          provider: "antigravity",
          cwd: "/tmp/workspace",
          environment: { HOME: "/tmp/other-home" },
        });
        expect(seenSettings).toHaveLength(3);
        expect(repeatedEnvCommands.cached).toBe(true);
      }).pipe(Effect.scoped, Effect.provide(testLayer)),
    );
  });

  it("supports approval-required permission cards and full-access auto-approval", async () => {
    let permissionHandler:
      | Parameters<AcpSessionRuntimeShape["handleRequestPermission"]>[0]
      | undefined;
    let approvalOutcomeInPrompt: unknown;
    let fullAccessOutcomeInPrompt: unknown;
    let activeThreadRole: "approval" | "full-access" = "approval";
    const baseRuntime = makeFakeAcpSessionRuntime({
      prompt: () =>
        Effect.gen(function* () {
          const outcome = yield* permissionHandler!({
            sessionId: "acp-test-session",
            toolCall: { toolCallId: "tc-1", kind: "execute", title: "echo ok" },
            options: [
              { optionId: "allow-once", name: "Allow once", kind: "allow_once" },
              { optionId: "reject-once", name: "Reject once", kind: "reject_once" },
            ],
          });
          if (activeThreadRole === "approval") {
            approvalOutcomeInPrompt = outcome;
          } else {
            fullAccessOutcomeInPrompt = outcome;
          }
          return { stopReason: "end_turn" as const };
        }),
    });
    const runtime: AcpSessionRuntimeShape = {
      ...baseRuntime,
      handleRequestPermission: (handler) =>
        Effect.sync(() => {
          permissionHandler = handler;
        }),
      getModeState: Effect.succeed({
        currentModeId: "default",
        availableModes: [
          { id: "default", name: "Default" },
          { id: "auto", name: "Auto" },
          { id: "plan", name: "Plan" },
        ],
      }),
    };

    const testLayer = makeAntigravityAcpAdapterLive({
      makeRuntime: () => Effect.succeed(runtime),
    }).pipe(
      Layer.provideMerge(Layer.succeed(ServerConfig, TEST_SERVER_CONFIG)),
      Layer.provideMerge(NodeServices.layer),
    );

    await Effect.runPromise(
      Effect.gen(function* () {
        const adapter = yield* AntigravityAdapter;
        const collectedEvents: ProviderRuntimeEvent[] = [];
        const collectorFiber = yield* Stream.runForEach(adapter.streamEvents, (event) =>
          Effect.sync(() => {
            collectedEvents.push(event);
          }),
        ).pipe(Effect.forkScoped);
        yield* Effect.yieldNow;

        const approvalThreadId = ThreadId.makeUnsafe("thread-approval");
        yield* adapter.startSession({
          threadId: approvalThreadId,
          provider: "antigravity",
          runtimeMode: "approval-required",
          cwd: "/tmp/workspace",
        });

        activeThreadRole = "approval";
        const approvalTurn = yield* adapter.sendTurn({
          threadId: approvalThreadId,
          input: "Run shell",
        });

        let openedEvent: Extract<ProviderRuntimeEvent, { type: "request.opened" }> | undefined;
        for (let i = 0; i < 40; i += 1) {
          openedEvent = collectedEvents.find(
            (e): e is Extract<ProviderRuntimeEvent, { type: "request.opened" }> =>
              e.type === "request.opened" && e.threadId === approvalThreadId,
          );
          if (openedEvent) break;
          yield* Effect.sleep(5);
        }
        expect(openedEvent).toBeDefined();

        yield* adapter.respondToRequest(
          approvalThreadId,
          openedEvent!.requestId as unknown as Parameters<typeof adapter.respondToRequest>[1],
          "accept",
        );
        while (
          !collectedEvents.some(
            (e) => e.type === "turn.completed" && e.turnId === approvalTurn.turnId,
          )
        ) {
          yield* Effect.sleep(5);
        }
        expect(approvalOutcomeInPrompt).toEqual({
          outcome: { outcome: "selected", optionId: "allow-once" },
        });

        const fullAccessThreadId = ThreadId.makeUnsafe("thread-full-access");
        yield* adapter.startSession({
          threadId: fullAccessThreadId,
          provider: "antigravity",
          runtimeMode: "full-access",
          cwd: "/tmp/workspace",
        });
        activeThreadRole = "full-access";
        const fullAccessTurn = yield* adapter.sendTurn({
          threadId: fullAccessThreadId,
          input: "Run shell without prompt",
        });
        while (
          !collectedEvents.some(
            (e) => e.type === "turn.completed" && e.turnId === fullAccessTurn.turnId,
          )
        ) {
          yield* Effect.sleep(5);
        }
        expect(fullAccessOutcomeInPrompt).toEqual({
          outcome: { outcome: "selected", optionId: "allow-once" },
        });

        yield* Fiber.interrupt(collectorFiber);
      }).pipe(Effect.scoped, Effect.provide(testLayer)),
    );
  });

  it("emits UsageUpdated outside turns, captures plan proposals once per plan turn, forwards additionalDirectories, and reads external threads", async () => {
    const eventQueue = await Effect.runPromise(Queue.unbounded<AcpParsedSessionEvent>());
    let enqueuedCount = 0;
    const emitAcpEvent = (event: AcpParsedSessionEvent) =>
      Effect.gen(function* () {
        enqueuedCount += 1;
        yield* Queue.offer(eventQueue, event);
      });

    const recordedAdditionalDirs: Array<ReadonlyArray<string> | undefined> = [];
    let sessionUpdateHandler:
      | Parameters<AcpSessionRuntimeShape["handleSessionUpdate"]>[0]
      | undefined;
    let loadCloseCalls = 0;

    const planArtifact = extractAntigravityPlanArtifactMarkdown({
      toolCallId: "plan-edit-1",
      kind: "edit",
      detail: "/tmp/brain/plan.md",
      data: {
        rawInput: {
          Path: "/tmp/brain/plan.md",
          Content: "# Plan Title\n\n- Step 1\n",
        },
      },
    });
    expect(planArtifact).toBe("# Plan Title\n\n- Step 1");
    // Live agy 1.5.9 names the artifact implementation_plan.md.
    expect(
      extractAntigravityPlanArtifactMarkdown({
        toolCallId: "plan-edit-2",
        kind: "edit",
        detail: "/tmp/brain/implementation_plan.md",
        data: { rawInput: { Path: "/tmp/brain/implementation_plan.md", Content: "# Impl\n" } },
      }),
    ).toBe("# Impl");
    expect(
      extractAntigravityPlanArtifactMarkdown({
        toolCallId: "plan-edit-3",
        kind: "edit",
        detail: "/tmp/workspace/airplan.md",
        data: { rawInput: { Path: "/tmp/workspace/airplan.md", Content: "x" } },
      }),
    ).toBeUndefined();

    const testLayer = makeAntigravityAcpAdapterLive({
      makeRuntime: (input) =>
        Effect.sync(() => {
          recordedAdditionalDirs.push(input.additionalDirectories);
          const base = makeFakeAcpSessionRuntime({
            prompt: ({ prompt }) =>
              Effect.gen(function* () {
                const text = prompt
                  .filter(
                    (b): b is Extract<Acp.ContentBlock, { type: "text" }> => b.type === "text",
                  )
                  .map((b) => b.text)
                  .join("\n");
                if (text.includes("PLAN_TURN")) {
                  yield* emitAcpEvent({
                    _tag: "ToolCallUpdated",
                    toolCall: {
                      toolCallId: "plan-call-1",
                      kind: "edit",
                      status: "completed",
                      detail: "/tmp/brain/plan.md",
                      data: {
                        rawInput: {
                          Path: "/tmp/brain/plan.md",
                          Content: "# Artifact Plan\n\n1. Step A\n",
                        },
                      },
                    },
                    rawPayload: {},
                  });
                  yield* emitAcpEvent({
                    _tag: "ContentDelta",
                    itemId: "plan-msg",
                    text: "Created plan artifact.",
                    streamKind: "assistant_text",
                    rawPayload: {},
                  });
                } else {
                  yield* emitAcpEvent({
                    _tag: "ContentDelta",
                    itemId: "normal-msg",
                    text: "Normal response",
                    streamKind: "assistant_text",
                    rawPayload: {},
                  });
                }
                return {
                  stopReason: "end_turn" as const,
                  usage: {
                    inputTokens: 100,
                    outputTokens: 50,
                    totalTokens: 150,
                  },
                };
              }),
          });
          if (input.sessionSetupMode === "load-only") {
            return {
              ...base,
              handleSessionUpdate: (handler) =>
                Effect.sync(() => {
                  sessionUpdateHandler = handler;
                }),
              start: () =>
                Effect.gen(function* () {
                  yield* sessionUpdateHandler!({
                    sessionId: "ext-agy-1",
                    update: {
                      sessionUpdate: "user_message_chunk",
                      content: { type: "text", text: "Hello agy" },
                    },
                  });
                  yield* sessionUpdateHandler!({
                    sessionId: "ext-agy-1",
                    update: {
                      sessionUpdate: "agent_message_chunk",
                      content: { type: "text", text: "Hi from agy" },
                    },
                  });
                  return {
                    sessionId: "ext-agy-1",
                    initializeResult: {
                      protocolVersion: 1,
                      loadSession: true,
                      sessionCapabilities: { close: {}, list: {} },
                      agentCapabilities: {
                        loadSession: true,
                        sessionCapabilities: { close: {}, list: {} },
                      },
                    } as Acp.InitializeResponse,
                    sessionSetupResult: { sessionId: "ext-agy-1" } as Acp.LoadSessionResponse,
                    modelConfigId: undefined,
                    sessionSetupMethod: "load" as const,
                  };
                }),
              request: (method) =>
                method === "session/list"
                  ? Effect.succeed({
                      sessions: [{ sessionId: "ext-agy-1", cwd: "/tmp/cli-project" }],
                    })
                  : Effect.succeed({}),
              closeSession: () =>
                Effect.sync(() => {
                  loadCloseCalls += 1;
                }),
            } satisfies AcpSessionRuntimeShape;
          }
          return {
            ...base,
            getEvents: () => Stream.fromQueue(eventQueue),
            sessionUpdatesEnqueuedCount: Effect.sync(() => enqueuedCount),
            getModeState: Effect.succeed({
              currentModeId: "default",
              availableModes: [
                { id: "default", name: "Default" },
                { id: "plan", name: "Plan" },
              ],
            }),
          } satisfies AcpSessionRuntimeShape;
        }),
    }).pipe(
      Layer.provideMerge(Layer.succeed(ServerConfig, TEST_SERVER_CONFIG)),
      Layer.provideMerge(NodeServices.layer),
    );

    await Effect.runPromise(
      Effect.gen(function* () {
        const adapter = yield* AntigravityAdapter;
        const caps = yield* adapter.getComposerCapabilities!();
        expect(caps.supportsThreadImport).toBe(true);

        const external = yield* adapter.readExternalThread!({ externalThreadId: "ext-agy-1" });
        expect(external.cwd).toBe("/tmp/cli-project");
        expect(external.turns).toHaveLength(1);
        expect(external.turns[0]?.items).toEqual([
          { type: "antigravityMessage", role: "user", text: "Hello agy" },
          { type: "antigravityMessage", role: "assistant", text: "Hi from agy" },
        ]);
        expect(loadCloseCalls).toBe(1);

        const collectedEvents: ProviderRuntimeEvent[] = [];
        const collectorFiber = yield* Stream.runForEach(adapter.streamEvents, (event) =>
          Effect.sync(() => {
            collectedEvents.push(event);
          }),
        ).pipe(Effect.forkScoped);

        const threadId = ThreadId.makeUnsafe("thread-plan-usage");
        yield* adapter.startSession({
          threadId,
          provider: "antigravity",
          runtimeMode: "full-access",
          cwd: "/tmp/workspace",
          additionalDirectories: ["/tmp/extra-dir"],
        });
        expect(recordedAdditionalDirs).toContainEqual(["/tmp/extra-dir"]);

        // Out-of-turn UsageUpdated emits with turnId undefined and sets maxTokens window
        yield* emitAcpEvent({
          _tag: "UsageUpdated",
          usage: { usedTokens: 0, maxTokens: 524_288, compactsAutomatically: true },
          rawPayload: {},
        });
        while (
          !collectedEvents.some(
            (e) => e.type === "thread.token-usage.updated" && e.turnId === undefined,
          )
        ) {
          yield* Effect.sleep(5);
        }

        const planTurn = yield* adapter.sendTurn({
          threadId,
          input: "PLAN_TURN",
          interactionMode: "plan",
        });
        while (
          !collectedEvents.some((e) => e.type === "turn.completed" && e.turnId === planTurn.turnId)
        ) {
          yield* Effect.sleep(5);
        }

        const planProposals = collectedEvents.filter(
          (e) => e.type === "turn.proposed.completed" && e.turnId === planTurn.turnId,
        );
        expect(planProposals).toHaveLength(1);
        if (planProposals[0]?.type === "turn.proposed.completed") {
          expect(planProposals[0].payload.planMarkdown).toBe("# Artifact Plan\n\n1. Step A");
        }
        const promptUsage = collectedEvents.findLast(
          (e) => e.type === "thread.token-usage.updated" && e.turnId === planTurn.turnId,
        );
        if (promptUsage?.type === "thread.token-usage.updated") {
          expect(promptUsage.payload.usage.maxTokens).toBe(524_288);
        }

        const normalTurn = yield* adapter.sendTurn({
          threadId,
          input: "NORMAL_TURN",
          interactionMode: "default",
        });
        while (
          !collectedEvents.some(
            (e) => e.type === "turn.completed" && e.turnId === normalTurn.turnId,
          )
        ) {
          yield* Effect.sleep(5);
        }
        expect(
          collectedEvents.some(
            (e) => e.type === "turn.proposed.completed" && e.turnId === normalTurn.turnId,
          ),
        ).toBe(false);

        yield* Fiber.interrupt(collectorFiber);
      }).pipe(Effect.scoped, Effect.provide(testLayer)),
    );
  });

  it("splits replayed external user messages on messageId boundaries and assistant activity while keeping import text-only", async () => {
    let sessionUpdateHandler:
      | Parameters<AcpSessionRuntimeShape["handleSessionUpdate"]>[0]
      | undefined;

    const testLayer = makeAntigravityAcpAdapterLive({
      makeRuntime: () =>
        Effect.sync(() => {
          const base = makeFakeAcpSessionRuntime();
          return {
            ...base,
            handleSessionUpdate: (handler) =>
              Effect.sync(() => {
                sessionUpdateHandler = handler;
              }),
            start: () =>
              Effect.gen(function* () {
                // Consecutive user messages with distinct messageIds and no assistant reply in between
                yield* sessionUpdateHandler!({
                  sessionId: "ext-boundary-1",
                  update: {
                    sessionUpdate: "user_message_chunk",
                    messageId: "u1",
                    content: { type: "text", text: "First " },
                  },
                });
                yield* sessionUpdateHandler!({
                  sessionId: "ext-boundary-1",
                  update: {
                    sessionUpdate: "user_message_chunk",
                    messageId: "u1",
                    content: { type: "text", text: "prompt" },
                  },
                });
                yield* sessionUpdateHandler!({
                  sessionId: "ext-boundary-1",
                  update: {
                    sessionUpdate: "user_message_chunk",
                    messageId: "u2",
                    content: { type: "image", data: "AAAA", mimeType: "image/png" },
                  },
                });
                yield* sessionUpdateHandler!({
                  sessionId: "ext-boundary-1",
                  update: {
                    sessionUpdate: "user_message_chunk",
                    messageId: "u2",
                    content: { type: "text", text: "Second prompt" },
                  },
                });
                // Thought/tool activity without assistant text still splits the next user message
                yield* sessionUpdateHandler!({
                  sessionId: "ext-boundary-1",
                  update: {
                    sessionUpdate: "agent_thought_chunk",
                    content: { type: "text", text: "Thinking..." },
                  },
                });
                yield* sessionUpdateHandler!({
                  sessionId: "ext-boundary-1",
                  update: {
                    sessionUpdate: "tool_call",
                    toolCallId: "tc-1",
                    title: "Read file",
                    kind: "read",
                    status: "completed",
                  },
                });
                yield* sessionUpdateHandler!({
                  sessionId: "ext-boundary-1",
                  update: {
                    sessionUpdate: "user_message_chunk",
                    content: { type: "text", text: "Third prompt" },
                  },
                });
                yield* sessionUpdateHandler!({
                  sessionId: "ext-boundary-1",
                  update: {
                    sessionUpdate: "agent_message_chunk",
                    content: { type: "text", text: "Final reply" },
                  },
                });
                return {
                  sessionId: "ext-boundary-1",
                  initializeResult: {
                    protocolVersion: 1,
                    loadSession: true,
                    agentCapabilities: { loadSession: true, sessionCapabilities: { close: {} } },
                  } as Acp.InitializeResponse,
                  sessionSetupResult: { sessionId: "ext-boundary-1" } as Acp.LoadSessionResponse,
                  modelConfigId: undefined,
                  sessionSetupMethod: "load" as const,
                };
              }),
          } satisfies AcpSessionRuntimeShape;
        }),
    }).pipe(
      Layer.provideMerge(Layer.succeed(ServerConfig, TEST_SERVER_CONFIG)),
      Layer.provideMerge(NodeServices.layer),
    );

    await Effect.runPromise(
      Effect.gen(function* () {
        const adapter = yield* AntigravityAdapter;
        const external = yield* adapter.readExternalThread!({
          externalThreadId: "ext-boundary-1",
          cwd: "/tmp/workspace",
        });
        expect(external.turns).toHaveLength(3);
        expect(external.turns[0]?.items).toEqual([
          { type: "antigravityMessage", role: "user", text: "First prompt" },
        ]);
        expect(external.turns[1]?.items).toEqual([
          { type: "antigravityMessage", role: "user", text: "Second prompt" },
        ]);
        expect(external.turns[2]?.items).toEqual([
          { type: "antigravityMessage", role: "user", text: "Third prompt" },
          { type: "antigravityMessage", role: "assistant", text: "Final reply" },
        ]);
      }).pipe(Effect.scoped, Effect.provide(testLayer)),
    );
  });

  it("synthesizes reasoning item lifecycles for streaming thought chunks without itemId", async () => {
    const eventQueue = await Effect.runPromise(Queue.unbounded<AcpParsedSessionEvent>());
    let enqueuedCount = 0;
    const emitAcpEvent = (event: AcpParsedSessionEvent) =>
      Effect.gen(function* () {
        enqueuedCount += 1;
        yield* Queue.offer(eventQueue, event);
      });

    const mockRuntime: AcpSessionRuntimeShape = {
      handleRequestPermission: () => Effect.void,
      handleElicitation: () => Effect.void,
      handleReadTextFile: () => Effect.void,
      handleWriteTextFile: () => Effect.void,
      handleCreateTerminal: () => Effect.void,
      handleTerminalOutput: () => Effect.void,
      handleTerminalWaitForExit: () => Effect.void,
      handleTerminalKill: () => Effect.void,
      handleTerminalRelease: () => Effect.void,
      handleSessionUpdate: () => Effect.void,
      handleElicitationComplete: () => Effect.void,
      handleExtRequest: () => Effect.void,
      handleExtNotification: () => Effect.void,
      start: () =>
        Effect.succeed({
          sessionId: "conv-thought-1",
          initializeResult: { protocolVersion: 1 },
          sessionSetupResult: {
            sessionId: "conv-thought-1",
            configOptions: [...SAMPLE_CONFIG_OPTIONS],
          },
          modelConfigId: "model",
          sessionSetupMethod: "new" as const,
        }),
      prompt: () =>
        Effect.gen(function* () {
          yield* emitAcpEvent({
            _tag: "ContentDelta",
            text: "Checking the files ",
            streamKind: "reasoning_text",
            rawPayload: {},
          });
          yield* emitAcpEvent({
            _tag: "ContentDelta",
            text: "before editing.",
            streamKind: "reasoning_text",
            rawPayload: {},
          });
          yield* emitAcpEvent({
            _tag: "ContentDelta",
            itemId: "assistant-1",
            text: "Here is the answer.",
            streamKind: "assistant_text",
            rawPayload: {},
          });
          return { stopReason: "end_turn" as const };
        }),
      cancel: Effect.void,
      setModel: () => Effect.void,
      setConfigOption: () => Effect.succeed({ configOptions: [...SAMPLE_CONFIG_OPTIONS] }),
      setMode: () => Effect.succeed({}),
      getEvents: () => Stream.fromQueue(eventQueue),
      getConfigOptions: Effect.sync(() => [...SAMPLE_CONFIG_OPTIONS]),
      getAvailableCommands: Effect.succeed([]),
      getModeState: Effect.succeed({
        currentModeId: "default",
        availableModes: [{ id: "default", name: "Default" }],
      }),
      awaitLoadReplayReady: Effect.void,
      sessionUpdatesEnqueuedCount: Effect.sync(() => enqueuedCount),
      awaitExit: Effect.never,
      supportsSessionFork: Effect.succeed(false),
      supportsSessionRecovery: Effect.succeed(true),
      getSessionEpoch: () =>
        Effect.succeed({ generation: 1, activeSessionId: Option.some("conv-thinking-1") }),
      getPendingSessionNotificationCount: () => Effect.succeed(0),
      forkSession: () =>
        Effect.die("forkSession should not be called when supportsSessionFork is false"),
      closeSession: () => Effect.void,
      request: () => Effect.die("unexpected request"),
      notify: () => Effect.void,
    };

    const testLayer = makeAntigravityAcpAdapterLive({
      makeRuntime: () => Effect.succeed(mockRuntime),
    }).pipe(
      Layer.provideMerge(Layer.succeed(ServerConfig, TEST_SERVER_CONFIG)),
      Layer.provideMerge(NodeServices.layer),
    );

    const collected = await Effect.runPromise(
      Effect.gen(function* () {
        const adapter = yield* AntigravityAdapter;
        const eventsFiber = yield* Stream.takeUntil(
          adapter.streamEvents,
          (event) => event.type === "turn.completed",
        ).pipe(Stream.runCollect, Effect.forkChild);

        const session = yield* adapter.startSession({
          threadId: ThreadId.makeUnsafe("thread-antigravity-thinking"),
          provider: "antigravity",
          runtimeMode: "full-access",
          cwd: "/tmp/workspace",
        });
        yield* adapter.sendTurn({
          threadId: session.threadId,
          input: "Explain this",
        });
        return Array.from(yield* Fiber.join(eventsFiber));
      }).pipe(Effect.scoped, Effect.provide(testLayer)),
    );

    const reasoningStarted = collected.find(
      (event) => event.type === "item.started" && event.payload.itemType === "reasoning",
    );
    const reasoningDeltas = collected.filter(
      (event) => event.type === "content.delta" && event.payload.streamKind === "reasoning_text",
    );
    const reasoningCompleted = collected.find(
      (event) => event.type === "item.completed" && event.payload.itemType === "reasoning",
    );

    expect(reasoningStarted?.itemId).toBeTruthy();
    expect(reasoningDeltas).toHaveLength(2);
    expect(reasoningDeltas.every((event) => event.itemId === reasoningStarted?.itemId)).toBe(true);
    expect(reasoningCompleted?.itemId).toBe(reasoningStarted?.itemId);
    expect(
      reasoningCompleted?.type === "item.completed" ? reasoningCompleted.payload.detail : null,
    ).toBe("Checking the files before editing.");
    const reasoningCompletedIndex = collected.indexOf(reasoningCompleted!);
    const assistantDeltaIndex = collected.findIndex(
      (event) => event.type === "content.delta" && event.payload.streamKind === "assistant_text",
    );
    expect(reasoningCompletedIndex).toBeGreaterThan(-1);
    expect(reasoningCompletedIndex).toBeLessThan(assistantDeltaIndex);
  });

  it("keeps live UsageUpdated context occupancy instead of overwriting it with cumulative turn totalTokens", async () => {
    const eventQueue = await Effect.runPromise(Queue.unbounded<AcpParsedSessionEvent>());
    let enqueuedCount = 0;
    const emitAcpEvent = (event: AcpParsedSessionEvent) =>
      Effect.gen(function* () {
        enqueuedCount += 1;
        yield* Queue.offer(eventQueue, event);
      });

    const mockRuntime: AcpSessionRuntimeShape = {
      handleRequestPermission: () => Effect.void,
      handleElicitation: () => Effect.void,
      handleReadTextFile: () => Effect.void,
      handleWriteTextFile: () => Effect.void,
      handleCreateTerminal: () => Effect.void,
      handleTerminalOutput: () => Effect.void,
      handleTerminalWaitForExit: () => Effect.void,
      handleTerminalKill: () => Effect.void,
      handleTerminalRelease: () => Effect.void,
      handleSessionUpdate: () => Effect.void,
      handleElicitationComplete: () => Effect.void,
      handleExtRequest: () => Effect.void,
      handleExtNotification: () => Effect.void,
      start: () =>
        Effect.succeed({
          sessionId: "conv-usage-1",
          initializeResult: { protocolVersion: 1 },
          sessionSetupResult: {
            sessionId: "conv-usage-1",
            configOptions: [...SAMPLE_CONFIG_OPTIONS],
          },
          modelConfigId: "model",
          sessionSetupMethod: "new" as const,
        }),
      prompt: () =>
        Effect.gen(function* () {
          yield* emitAcpEvent({
            _tag: "UsageUpdated",
            usage: {
              usedTokens: 64_000,
              maxTokens: 1_048_576,
              usedPercent: (64_000 / 1_048_576) * 100,
              compactsAutomatically: true,
            },
            rawPayload: {},
          });
          yield* emitAcpEvent({
            _tag: "ContentDelta",
            itemId: "assistant-1",
            text: "Done.",
            streamKind: "assistant_text",
            rawPayload: {},
          });
          return {
            stopReason: "end_turn" as const,
            usage: {
              inputTokens: 210_000,
              cachedReadTokens: 35_000,
              cachedWriteTokens: 0,
              outputTokens: 4_000,
              thoughtTokens: 1_000,
              totalTokens: 250_000,
            },
          };
        }),
      cancel: Effect.void,
      setModel: () => Effect.void,
      setConfigOption: () => Effect.succeed({ configOptions: [...SAMPLE_CONFIG_OPTIONS] }),
      setMode: () => Effect.succeed({}),
      getEvents: () => Stream.fromQueue(eventQueue),
      getConfigOptions: Effect.sync(() => [...SAMPLE_CONFIG_OPTIONS]),
      getAvailableCommands: Effect.succeed([]),
      getModeState: Effect.succeed({
        currentModeId: "default",
        availableModes: [{ id: "default", name: "Default" }],
      }),
      awaitLoadReplayReady: Effect.void,
      sessionUpdatesEnqueuedCount: Effect.sync(() => enqueuedCount),
      awaitExit: Effect.never,
      supportsSessionFork: Effect.succeed(false),
      supportsSessionRecovery: Effect.succeed(true),
      getSessionEpoch: () =>
        Effect.succeed({ generation: 1, activeSessionId: Option.some("conv-usage-1") }),
      getPendingSessionNotificationCount: () => Effect.succeed(0),
      forkSession: () =>
        Effect.die("forkSession should not be called when supportsSessionFork is false"),
      closeSession: () => Effect.void,
      request: () => Effect.die("unexpected request"),
      notify: () => Effect.void,
    };

    const testLayer = makeAntigravityAcpAdapterLive({
      makeRuntime: () => Effect.succeed(mockRuntime),
    }).pipe(
      Layer.provideMerge(Layer.succeed(ServerConfig, TEST_SERVER_CONFIG)),
      Layer.provideMerge(NodeServices.layer),
    );

    const collected = await Effect.runPromise(
      Effect.gen(function* () {
        const adapter = yield* AntigravityAdapter;
        const eventsFiber = yield* Stream.takeUntil(
          adapter.streamEvents,
          (event) => event.type === "turn.completed",
        ).pipe(Stream.runCollect, Effect.forkChild);

        const session = yield* adapter.startSession({
          threadId: ThreadId.makeUnsafe("thread-antigravity-usage-preserve"),
          provider: "antigravity",
          runtimeMode: "full-access",
          cwd: "/tmp/workspace",
        });
        yield* adapter.sendTurn({
          threadId: session.threadId,
          input: "Multi-step work",
        });
        return Array.from(yield* Fiber.join(eventsFiber));
      }).pipe(Effect.scoped, Effect.provide(testLayer)),
    );

    const finalUsage = collected.findLast((event) => event.type === "thread.token-usage.updated");
    expect(finalUsage?.type).toBe("thread.token-usage.updated");
    if (finalUsage?.type === "thread.token-usage.updated") {
      expect(finalUsage.payload.usage).toMatchObject({
        usedTokens: 64_000,
        totalProcessedTokens: 250_000,
        maxTokens: 1_048_576,
      });
    }
  });

  it("skips redundant model/mode RPCs on warm turns, protects async background work, and renews gateway credentials in place", async () => {
    const eventQueue = await Effect.runPromise(Queue.unbounded<AcpParsedSessionEvent>());
    let enqueuedCount = 0;
    let configCalls = 0;
    let modeCalls = 0;
    let reloadCalls = 0;
    let revokedTokens: string[] = [];
    let issuedCount = 0;
    let cancelSignal: (() => void) | undefined;

    const offer = (event: AcpParsedSessionEvent) =>
      Effect.gen(function* () {
        enqueuedCount += 1;
        yield* Queue.offer(eventQueue, event);
      });

    const mockRuntime: AcpSessionRuntimeShape = {
      handleRequestPermission: () => Effect.void,
      handleElicitation: () => Effect.void,
      handleReadTextFile: () => Effect.void,
      handleWriteTextFile: () => Effect.void,
      handleCreateTerminal: () => Effect.void,
      handleTerminalOutput: () => Effect.void,
      handleTerminalWaitForExit: () => Effect.void,
      handleTerminalKill: () => Effect.void,
      handleTerminalRelease: () => Effect.void,
      handleSessionUpdate: () => Effect.void,
      handleElicitationComplete: () => Effect.void,
      handleExtRequest: () => Effect.void,
      handleExtNotification: () => Effect.void,
      start: () =>
        Effect.succeed({
          sessionId: "conv-bg-1",
          initializeResult: {
            protocolVersion: 1,
            agentCapabilities: { loadSession: true },
          },
          sessionSetupResult: {
            sessionId: "conv-bg-1",
            configOptions: [...SAMPLE_CONFIG_OPTIONS],
          },
          modelConfigId: "model",
          sessionSetupMethod: "new" as const,
        }),
      prompt: (payload) =>
        Effect.gen(function* () {
          const text = payload.prompt
            .filter((part): part is { type: "text"; text: string } => part.type === "text")
            .map((part) => part.text)
            .join("\n");
          if (text.includes("LAUNCH_BG")) {
            yield* offer({
              _tag: "ToolCallUpdated",
              toolCall: {
                toolCallId: "tc-bg-cmd",
                kind: "execute",
                status: "completed",
                title: "run_command",
                detail: "Command running in the background with task id: task-dev-1",
                data: {
                  tool: "run_command",
                  rawInput: { CommandLine: "bun run dev", IsDaemon: true, WaitMsBeforeAsync: 500 },
                  rawOutput: {
                    output: "Tool is running as a background task with task id: task-dev-1",
                  },
                },
              },
              rawPayload: {},
            });
            yield* offer({
              _tag: "ToolCallUpdated",
              toolCall: {
                toolCallId: "tc-sub-1",
                kind: "subagent",
                status: "completed",
                title: "invoke_subagent",
                detail: "Subagent launched",
                data: {
                  tool: "invoke_subagent",
                  rawInput: { TypeName: "research", Role: "Deep Auditor", Prompt: "audit" },
                  rawOutput: { conversationId: "sub-conv-42" },
                },
              },
              rawPayload: {},
            });
            return { stopReason: "end_turn" as const };
          }
          if (text.includes("STOP_BG")) {
            yield* offer({
              _tag: "ToolCallUpdated",
              toolCall: {
                toolCallId: "tc-kill-cmd",
                kind: "other",
                status: "completed",
                title: "manage_task",
                detail: "Killed task-dev-1",
                data: {
                  tool: "manage_task",
                  rawInput: { Action: "kill", TaskId: "task-dev-1" },
                },
              },
              rawPayload: {},
            });
            yield* offer({
              _tag: "ToolCallUpdated",
              toolCall: {
                toolCallId: "tc-kill-sub",
                kind: "other",
                status: "completed",
                title: "manage_subagents",
                detail: "Killed sub-conv-42",
                data: {
                  tool: "manage_subagents",
                  rawInput: { Action: "kill", ConversationIds: ["sub-conv-42"] },
                },
              },
              rawPayload: {},
            });
            return { stopReason: "end_turn" as const };
          }
          if (text.includes("INTERRUPT_ME")) {
            return yield* Effect.callback<{ stopReason: "cancelled" }>((resume) => {
              cancelSignal = () => resume(Effect.succeed({ stopReason: "cancelled" }));
            });
          }
          return { stopReason: "end_turn" as const };
        }),
      cancel: Effect.sync(() => {
        cancelSignal?.();
      }),
      setModel: () => Effect.void,
      setConfigOption: () => {
        configCalls += 1;
        return Effect.succeed({ configOptions: [...SAMPLE_CONFIG_OPTIONS] });
      },
      setMode: () => {
        modeCalls += 1;
        return Effect.succeed({});
      },
      reloadSession: (buildMcpServers) =>
        Effect.sync(() => {
          reloadCalls += 1;
          const servers = buildMcpServers({
            protocolVersion: 1,
            agentCapabilities: { loadSession: true, mcpCapabilities: { http: true } },
          });
          return servers.length > 0;
        }),
      getEvents: () => Stream.fromQueue(eventQueue),
      getConfigOptions: Effect.sync(() => [...SAMPLE_CONFIG_OPTIONS]),
      getAvailableCommands: Effect.succeed([]),
      getModeState: Effect.succeed({
        currentModeId: "default",
        availableModes: [{ id: "default", name: "Default" }],
      }),
      awaitLoadReplayReady: Effect.void,
      sessionUpdatesEnqueuedCount: Effect.sync(() => enqueuedCount),
      awaitExit: Effect.never,
      supportsSessionFork: Effect.succeed(false),
      supportsSessionRecovery: Effect.succeed(true),
      getSessionEpoch: () =>
        Effect.succeed({ generation: 1, activeSessionId: Option.some("conv-bg-1") }),
      getPendingSessionNotificationCount: () => Effect.succeed(0),
      forkSession: () => Effect.die("unexpected fork"),
      closeSession: () => Effect.void,
      request: () => Effect.die("unexpected request"),
      notify: () => Effect.void,
    };

    const { AgentGatewayCredentials } =
      await import("../../agentGateway/Services/AgentGatewayCredentials.ts");
    const fakeCredentials = {
      connectionForThread: (threadId: ThreadId) => {
        issuedCount += 1;
        return {
          url: "http://127.0.0.1:9999/mcp",
          bearerToken: `token-${threadId}-${issuedCount}`,
        };
      },
      revokeSessionToken: (token: string) => {
        revokedTokens.push(token);
      },
      stdioProxy: { command: "node", args: ["proxy.js"] },
    };

    const testLayer = makeAntigravityAcpAdapterLive({
      makeRuntime: () => Effect.succeed(mockRuntime),
    }).pipe(
      Layer.provideMerge(Layer.succeed(ServerConfig, TEST_SERVER_CONFIG)),
      Layer.provideMerge(Layer.succeed(AgentGatewayCredentials, fakeCredentials as never)),
      Layer.provideMerge(NodeServices.layer),
    );

    const events: ProviderRuntimeEvent[] = [];
    await Effect.runPromise(
      Effect.gen(function* () {
        const adapter = yield* AntigravityAdapter;
        const collector = yield* Stream.runForEach(adapter.streamEvents, (event) =>
          Effect.sync(() => {
            events.push(event);
          }),
        ).pipe(Effect.forkChild);

        const threadId = ThreadId.makeUnsafe("thread-antigravity-bg-warm");
        yield* adapter.startSession({
          threadId,
          provider: "antigravity",
          runtimeMode: "full-access",
          cwd: "/tmp/workspace",
          modelSelection: { provider: "antigravity", model: "gemini-3.8-flash" },
        });
        const configCallsAfterStart = configCalls;

        // Turn 1: launch background command + async subagent
        const turn1 = yield* adapter.sendTurn({
          threadId,
          input: "LAUNCH_BG",
          modelSelection: { provider: "antigravity", model: "gemini-3.8-flash" },
        });
        while (!events.some((e) => e.type === "turn.completed" && e.turnId === turn1.turnId)) {
          yield* Effect.sleep(10);
        }
        // Background tasks MUST remain live (started, NOT completed) after turn 1 finishes.
        const startedIds = events
          .filter((e) => e.type === "task.started")
          .map((e) => e.payload.taskId);
        const completedBeforeStopIds = events
          .filter((e) => e.type === "task.completed")
          .map((e) => e.payload.taskId);
        expect(startedIds).toContain("task-dev-1");
        expect(startedIds).toContain("tc-sub-1");
        expect(completedBeforeStopIds).not.toContain("task-dev-1");
        expect(completedBeforeStopIds).not.toContain("tc-sub-1");

        // Turn 2: same model + same interaction mode -> zero redundant config/mode RPCs!
        const configCallsBeforeTurn2 = configCalls;
        const modeCallsBeforeTurn2 = modeCalls;
        const turn2 = yield* adapter.sendTurn({
          threadId,
          input: "STOP_BG",
          modelSelection: { provider: "antigravity", model: "gemini-3.8-flash" },
        });
        while (!events.some((e) => e.type === "turn.completed" && e.turnId === turn2.turnId)) {
          yield* Effect.sleep(10);
        }
        expect(configCalls).toBe(configCallsBeforeTurn2);
        expect(configCalls).toBe(configCallsAfterStart);
        expect(modeCalls).toBe(modeCallsBeforeTurn2);

        const completedAfterKillIds = events
          .filter((e) => e.type === "task.completed")
          .map((e) => e.payload.taskId);
        expect(completedAfterKillIds).toContain("task-dev-1");
        expect(completedAfterKillIds).toContain("tc-sub-1");

        // Turn 3: interrupt -> old token revoked, renewAgentGatewayCredential reloads in place
        const turn3 = yield* adapter.sendTurn({
          threadId,
          input: "INTERRUPT_ME",
          modelSelection: { provider: "antigravity", model: "gemini-3.8-flash" },
        });
        while (!cancelSignal) {
          yield* Effect.sleep(5);
        }
        yield* adapter.interruptTurn(threadId, turn3.turnId);
        while (!events.some((e) => e.type === "turn.completed" && e.turnId === turn3.turnId)) {
          yield* Effect.sleep(10);
        }
        expect(yield* adapter.agentGatewayCredentialRetired!(threadId)).toBe(true);
        expect(revokedTokens).toContain(`token-${threadId}-1`);

        const renewed = yield* adapter.renewAgentGatewayCredential!(threadId);
        expect(renewed).toBe(true);
        expect(reloadCalls).toBe(1);
        expect(issuedCount).toBe(2);
        expect(yield* adapter.agentGatewayCredentialRetired!(threadId)).toBe(false);
        expect(yield* adapter.hasSession(threadId)).toBe(true);

        yield* Fiber.interrupt(collector);
      }).pipe(Effect.scoped, Effect.provide(testLayer)),
    );
  });

  it("cancels a turn cleanly when interruptTurn lands while startAntigravityTurn is still awaiting session configuration", async () => {
    let promptCalls = 0;
    let cancelCalls = 0;
    const configEntered = Effect.runSync(Deferred.make<void>());
    const configGate = Effect.runSync(Deferred.make<void>());
    const events: Array<ProviderRuntimeEvent> = [];

    const mockRuntime: AcpSessionRuntimeShape = {
      ...makeFakeAcpSessionRuntime({
        prompt: () =>
          Effect.sync(() => {
            promptCalls += 1;
            return { stopReason: "end_turn" } as Acp.PromptResponse;
          }),
      }),
      getConfigOptions: Effect.sync(() => [...SAMPLE_CONFIG_OPTIONS]),
      setConfigOption: (configId, value) =>
        configId === "model" && value === "gemini-3.8-flash"
          ? Deferred.succeed(configEntered, undefined).pipe(
              Effect.andThen(Deferred.await(configGate)),
              Effect.as({ configOptions: [...SAMPLE_CONFIG_OPTIONS] }),
            )
          : Effect.succeed({ configOptions: [...SAMPLE_CONFIG_OPTIONS] }),
      cancel: Effect.sync(() => {
        cancelCalls += 1;
      }),
    };

    const testLayer = makeAntigravityAcpAdapterLive({
      makeRuntime: () => Effect.succeed(mockRuntime),
    }).pipe(
      Layer.provideMerge(Layer.succeed(ServerConfig, TEST_SERVER_CONFIG)),
      Layer.provideMerge(NodeServices.layer),
    );

    await Effect.runPromise(
      Effect.gen(function* () {
        const adapter = yield* AntigravityAdapter;
        const collector = yield* Stream.runForEach(adapter.streamEvents, (event) =>
          Effect.sync(() => {
            events.push(event);
          }),
        ).pipe(Effect.forkChild);

        const threadId = ThreadId.makeUnsafe("thread-antigravity-startup-interrupt");
        yield* adapter.startSession({
          provider: "antigravity",
          threadId,
          cwd: "/tmp/workspace",
          runtimeMode: "full-access",
          modelSelection: { provider: "antigravity", model: "gemini-4-argon" },
        });

        const sendFiber = yield* adapter
          .sendTurn({
            threadId,
            input: "should be cancelled before prompt",
            modelSelection: { provider: "antigravity", model: "gemini-3.8-flash" },
          })
          .pipe(Effect.forkChild);

        // Wait until sendTurn is inside startAntigravityTurn configuration (turnStarting=true, activeTurnId=undefined).
        yield* Deferred.await(configEntered);
        yield* adapter.interruptTurn(threadId, TurnId.makeUnsafe("projected-turn"));
        yield* Deferred.succeed(configGate, undefined);

        const turn = yield* Fiber.join(sendFiber);
        while (!events.some((e) => e.type === "turn.completed" && e.turnId === turn.turnId)) {
          yield* Effect.sleep(10);
        }

        expect(cancelCalls).toBe(1);
        expect(promptCalls).toBe(0);
        const completed = events.find(
          (e) => e.type === "turn.completed" && e.turnId === turn.turnId,
        );
        expect(completed?.type === "turn.completed" ? completed.payload.state : null).toBe(
          "cancelled",
        );
        yield* Fiber.interrupt(collector);
      }).pipe(Effect.scoped, Effect.provide(testLayer)),
    );
  });

  it("bounds renewAgentGatewayCredential instead of waiting 30s when reloadSession stalls", async () => {
    let cancelSignal: Deferred.Deferred<void> | undefined;
    let reloadCalls = 0;
    const mockRuntime: AcpSessionRuntimeShape = {
      ...makeFakeAcpSessionRuntime({
        prompt: () =>
          Effect.gen(function* () {
            cancelSignal = yield* Deferred.make<void>();
            yield* Deferred.await(cancelSignal);
            return { stopReason: "cancelled" } as Acp.PromptResponse;
          }),
      }),
      cancel: Effect.suspend(() =>
        cancelSignal ? Deferred.succeed(cancelSignal, undefined).pipe(Effect.asVoid) : Effect.void,
      ),
      reloadSession: () =>
        Effect.suspend(() => {
          reloadCalls += 1;
          return Effect.never;
        }),
    };

    const fakeCredentials = {
      connectionForThread: (threadId: ThreadId) => ({
        url: "http://127.0.0.1:9999/mcp",
        bearerToken: `token-${threadId}`,
        connectors: [],
      }),
      revokeSessionToken: () => undefined,
      stdioProxy: { command: "node", args: ["proxy.js"] },
    };

    const { AgentGatewayCredentials } =
      await import("../../agentGateway/Services/AgentGatewayCredentials.ts");
    const testLayer = makeAntigravityAcpAdapterLive({
      makeRuntime: () => Effect.succeed(mockRuntime),
    }).pipe(
      Layer.provideMerge(Layer.succeed(ServerConfig, TEST_SERVER_CONFIG)),
      Layer.provideMerge(Layer.succeed(AgentGatewayCredentials, fakeCredentials as never)),
      Layer.provideMerge(NodeServices.layer),
    );

    await Effect.runPromise(
      Effect.gen(function* () {
        const adapter = yield* AntigravityAdapter;
        const threadId = ThreadId.makeUnsafe("thread-antigravity-renew-timeout");
        yield* adapter.startSession({
          provider: "antigravity",
          threadId,
          cwd: "/tmp/workspace",
          runtimeMode: "full-access",
          modelSelection: { provider: "antigravity", model: "gemini-3.8-flash" },
        });
        const turn = yield* adapter.sendTurn({
          threadId,
          input: "interrupt then stall reload",
          modelSelection: { provider: "antigravity", model: "gemini-3.8-flash" },
        });
        while (!cancelSignal) {
          yield* Effect.sleep(5);
        }
        yield* adapter.interruptTurn(threadId, turn.turnId);
        // Session stayed warm after clean cancel; now reloadSession stalls and must time out at 3s.
        expect(yield* adapter.hasSession(threadId)).toBe(true);
        const startedAt = Date.now();
        const renewed = yield* adapter.renewAgentGatewayCredential!(threadId);
        const elapsedMs = Date.now() - startedAt;
        expect(reloadCalls).toBe(1);
        expect(renewed).toBe(false);
        expect(elapsedMs).toBeGreaterThanOrEqual(2_500);
        expect(elapsedMs).toBeLessThan(6_000);
      }).pipe(Effect.scoped, Effect.provide(testLayer)),
    );
  }, 10_000);
});

const makeAntigravityMcpTestLayer = (options: {
  readonly promptTexts: string[];
  readonly mcpCapabilities?: Acp.McpCapabilities;
}) => {
  const baseRuntime = makeFakeAcpSessionRuntime({
    prompt: (payload) =>
      Effect.sync(() => {
        options.promptTexts.push(
          payload.prompt
            .filter((part): part is { type: "text"; text: string } => part.type === "text")
            .map((part) => part.text)
            .join("\n"),
        );
        return { stopReason: "end_turn" } as Acp.PromptResponse;
      }),
  });
  const fakeCredentials = {
    connectionForThread: (threadId: ThreadId) => ({
      url: "http://127.0.0.1:9999/mcp",
      bearerToken: `token-${threadId}`,
      connectors: [{ name: "linear", url: "http://127.0.0.1:9999/connectors/linear" }],
    }),
    revokeSessionToken: () => undefined,
    stdioProxy: { command: "node", args: ["proxy.js"] },
  };
  return Effect.promise(
    () => import("../../agentGateway/Services/AgentGatewayCredentials.ts"),
  ).pipe(
    Effect.map(({ AgentGatewayCredentials }) =>
      makeAntigravityAcpAdapterLive({
        makeRuntime: (input) =>
          Effect.succeed({
            ...baseRuntime,
            start: () =>
              Effect.sync(() => {
                const initializeResult = {
                  protocolVersion: 1,
                  agentCapabilities: options.mcpCapabilities
                    ? { mcpCapabilities: options.mcpCapabilities }
                    : {},
                } as Acp.InitializeResponse;
                // The real runtime builds the servers for `session/new` here.
                input.buildMcpServers?.(initializeResult);
                return {
                  sessionId: "acp-mcp-session",
                  initializeResult,
                  sessionSetupResult: {} as Acp.NewSessionResponse,
                  modelConfigId: undefined,
                  sessionSetupMethod: "new" as const,
                };
              }),
          }),
      }).pipe(
        Layer.provideMerge(Layer.succeed(ServerConfig, TEST_SERVER_CONFIG)),
        Layer.provideMerge(Layer.succeed(AgentGatewayCredentials, fakeCredentials as never)),
        Layer.provideMerge(NodeServices.layer),
      ),
    ),
  );
};

const startAntigravityMcpTestSession = (threadId: ThreadId) =>
  Effect.gen(function* () {
    const adapter = yield* AntigravityAdapter;
    yield* adapter.startSession({
      threadId,
      provider: "antigravity",
      runtimeMode: "full-access",
      cwd: "/tmp/workspace",
      modelSelection: { provider: "antigravity", model: "gemini-3.8-flash" },
    });
    return adapter;
  });

describe("AntigravityAcpAdapter MCP status and Saint-handled slash commands", () => {
  it("reports the HTTP MCP servers Saint passed into the session as configured", async () => {
    const promptTexts: string[] = [];
    const layer = await Effect.runPromise(
      makeAntigravityMcpTestLayer({ promptTexts, mcpCapabilities: { http: true } }),
    );
    await Effect.runPromise(
      Effect.gen(function* () {
        const threadId = ThreadId.makeUnsafe("thread-antigravity-mcp-http");
        const adapter = yield* AntigravityAdapter;
        expect(yield* adapter.getMcpStatus!(threadId)).toEqual({
          supported: true,
          live: false,
          servers: [],
        });
        yield* startAntigravityMcpTestSession(threadId);
        const result = yield* adapter.getMcpStatus!(threadId);
        expect(result).toEqual({
          supported: true,
          live: true,
          servers: [
            { name: "saint", status: "configured", scope: "saint", transport: "http" },
            { name: "linear", status: "configured", scope: "saint", transport: "http" },
          ],
        });
        // Bearer tokens and URLs stay out of the status payload.
        expect(JSON.stringify(result)).not.toContain("token-");
        expect(JSON.stringify(result)).not.toContain("127.0.0.1");

        yield* adapter.stopSession(threadId);
        expect(yield* adapter.getMcpStatus!(threadId)).toEqual({
          supported: true,
          live: false,
          servers: [],
        });
      }).pipe(Effect.scoped, Effect.provide(layer)),
    );
  });

  it("reports the stdio proxy for agents without HTTP MCP support", async () => {
    const promptTexts: string[] = [];
    const layer = await Effect.runPromise(makeAntigravityMcpTestLayer({ promptTexts }));
    await Effect.runPromise(
      Effect.gen(function* () {
        const threadId = ThreadId.makeUnsafe("thread-antigravity-mcp-stdio");
        const adapter = yield* startAntigravityMcpTestSession(threadId);
        expect(yield* adapter.getMcpStatus!(threadId)).toEqual({
          supported: true,
          live: true,
          servers: [{ name: "saint", status: "configured", scope: "saint", transport: "stdio" }],
        });
      }).pipe(Effect.scoped, Effect.provide(layer)),
    );
  });

  it("refuses Saint-handled slash commands before session/prompt and forwards other text", async () => {
    const promptTexts: string[] = [];
    const layer = await Effect.runPromise(makeAntigravityMcpTestLayer({ promptTexts }));
    await Effect.runPromise(
      Effect.gen(function* () {
        const threadId = ThreadId.makeUnsafe("thread-antigravity-slash-guard");
        const adapter = yield* startAntigravityMcpTestSession(threadId);
        for (const input of [
          "/usage",
          "/quota",
          "/credits",
          "/context",
          "/mcp",
          "/model",
          "/config",
          "/help",
          "  /USAGE  ",
          "/usage is slow, why?",
        ]) {
          const error = yield* adapter.sendTurn({ threadId, input }).pipe(Effect.flip);
          expect(error).toBeInstanceOf(ProviderAdapterValidationError);
          if (error instanceof ProviderAdapterValidationError) {
            expect(error.operation).toBe("turn/start");
            expect(error.issue).toMatch(
              /^Saint handles \/[a-z]+ in the app; it is not sent to Antigravity's model\./,
            );
          }
        }
        expect(promptTexts).toEqual([]);

        yield* adapter.sendTurn({ threadId, input: "why is /usage slow?" });
        while (promptTexts.length < 1) yield* Effect.sleep(5);
        expect(promptTexts[0]).toContain("why is /usage slow?");
      }).pipe(Effect.scoped, Effect.provide(layer)),
    );
  });

  it("enriches invoke_subagent into collab cards and streams live child + nested subagent transcripts", async () => {
    const tempRoot = await nodeFs.mkdtemp(nodePath.join(nodeOs.tmpdir(), "saint-agy-subagents-"));
    try {
      const outerConvId = "conv-outer-subagent-1";
      const nestedConvId = "conv-nested-subagent-2";
      const outerLogsDir = nodePath.join(
        tempRoot,
        "antigravity-cli",
        "brain",
        outerConvId,
        ".system_generated",
        "logs",
      );
      const nestedLogsDir = nodePath.join(
        tempRoot,
        "antigravity-cli",
        "brain",
        nestedConvId,
        ".system_generated",
        "logs",
      );
      await nodeFs.mkdir(outerLogsDir, { recursive: true });
      await nodeFs.mkdir(nestedLogsDir, { recursive: true });

      // Nested grandchild transcript: runs a read tool and finishes with its report.
      const nestedLines = [
        JSON.stringify({
          step_index: 0,
          source: "USER_EXPLICIT",
          type: "USER_INPUT",
          status: "DONE",
          content: "<USER_REQUEST>\nVerify mobile 320px navbar overflow\n</USER_REQUEST>",
        }),
        JSON.stringify({
          step_index: 1,
          source: "MODEL",
          type: "PLANNER_RESPONSE",
          status: "DONE",
          model: "gemini-3.8-flash",
          input_tokens: 1200,
          cache_read_tokens: 400,
          output_tokens: 80,
          thinking: "Checking mobile 320px layout rules.",
          tool_calls: [
            {
              name: "read_file",
              args: { Path: JSON.stringify("src/ds/navbar.css") },
            },
          ],
        }),
        JSON.stringify({
          step_index: 2,
          source: "MODEL",
          type: "GENERIC",
          status: "DONE",
          content:
            "Created At: 2026-12-12T19:00:01+07:00\nCompleted At: 2026-12-12T19:00:02+07:00\n.ds-navbar { overflow-x: clip; }",
        }),
        JSON.stringify({
          step_index: 3,
          source: "MODEL",
          type: "PLANNER_RESPONSE",
          status: "DONE",
          model: "gemini-3.8-flash",
          input_tokens: 1500,
          cache_read_tokens: 1200,
          output_tokens: 60,
          content: "320px navbar verified clean with zero horizontal overflow.",
        }),
      ];
      await nodeFs.writeFile(
        nodePath.join(nestedLogsDir, "transcript.jsonl"),
        `${nestedLines.join("\n")}\n`,
        "utf8",
      );

      // Outer child transcript: spawns nested subagent, runs a tool, and finishes with truncated content backed by transcript_full.jsonl.
      const outerCompactLines = [
        JSON.stringify({
          step_index: 0,
          source: "USER_EXPLICIT",
          type: "USER_INPUT",
          status: "DONE",
          content:
            "<USER_REQUEST>\n<saint_host_context>\npolicy\n</saint_host_context>Audit responsive breakpoints across pages\n</USER_REQUEST>",
        }),
        JSON.stringify({
          step_index: 1,
          source: "MODEL",
          type: "PLANNER_RESPONSE",
          status: "DONE",
          model: "gemini-4-argon",
          input_tokens: 2400,
          cache_read_tokens: 800,
          output_tokens: 140,
          thinking: "Delegating 320px navbar check to a nested helper.",
          tool_calls: [
            {
              name: "invoke_subagent",
              args: {
                TypeName: JSON.stringify("research"),
                Role: JSON.stringify("Mobile Navbar Checker"),
                Model: JSON.stringify("flash"),
                Prompt: JSON.stringify("Verify mobile 320px navbar overflow"),
              },
            },
          ],
        }),
        JSON.stringify({
          step_index: 2,
          source: "MODEL",
          type: "GENERIC",
          status: "DONE",
          content: `Created At: 2026-12-12T19:00:00+07:00\nCompleted At: 2026-12-12T19:00:01+07:00\nSubagent launched successfully (conversation_id: ${nestedConvId})`,
        }),
        JSON.stringify({
          step_index: 3,
          source: "MODEL",
          type: "PLANNER_RESPONSE",
          status: "DONE",
          model: "gemini-4-argon",
          input_tokens: 2900,
          cache_read_tokens: 2400,
          output_tokens: 110,
          content: "Responsive audit complete <truncated>",
          truncated_fields: ["content"],
        }),
      ];
      const outerFullLines = [
        outerCompactLines[0]!,
        outerCompactLines[1]!,
        outerCompactLines[2]!,
        JSON.stringify({
          step_index: 3,
          source: "MODEL",
          type: "PLANNER_RESPONSE",
          status: "DONE",
          model: "gemini-4-argon",
          input_tokens: 2900,
          cache_read_tokens: 2400,
          output_tokens: 110,
          content: "Responsive audit complete across all 10 breakpoints with nested verification.",
        }),
      ];
      await nodeFs.writeFile(
        nodePath.join(outerLogsDir, "transcript.jsonl"),
        `${outerCompactLines.join("\n")}\n`,
        "utf8",
      );
      await nodeFs.writeFile(
        nodePath.join(outerLogsDir, "transcript_full.jsonl"),
        `${outerFullLines.join("\n")}\n`,
        "utf8",
      );

      const eventQueue = await Effect.runPromise(Queue.unbounded<AcpParsedSessionEvent>());
      let enqueuedCount = 0;
      const offer = (ev: AcpParsedSessionEvent) =>
        Queue.offer(eventQueue, ev).pipe(
          Effect.tap(() =>
            Effect.sync(() => {
              enqueuedCount += 1;
            }),
          ),
          Effect.asVoid,
        );

      const mockRuntime: AcpSessionRuntimeShape = {
        handleRequestPermission: () => Effect.void,
        handleElicitation: () => Effect.void,
        handleReadTextFile: () => Effect.void,
        handleWriteTextFile: () => Effect.void,
        handleCreateTerminal: () => Effect.void,
        handleTerminalOutput: () => Effect.void,
        handleTerminalWaitForExit: () => Effect.void,
        handleTerminalKill: () => Effect.void,
        handleTerminalRelease: () => Effect.void,
        handleSessionUpdate: () => Effect.void,
        handleElicitationComplete: () => Effect.void,
        handleExtRequest: () => Effect.void,
        handleExtNotification: () => Effect.void,
        start: () =>
          Effect.succeed({
            sessionId: "root-agy-session-1",
            initializeResult: {
              protocolVersion: 1,
              agentCapabilities: { loadSession: true },
            },
            sessionSetupResult: {
              sessionId: "root-agy-session-1",
              configOptions: [...SAMPLE_CONFIG_OPTIONS],
            },
            modelConfigId: "model",
            sessionSetupMethod: "new" as const,
          }),
        prompt: () =>
          Effect.gen(function* () {
            yield* offer({
              _tag: "ToolCallUpdated",
              toolCall: {
                toolCallId: "default_api:invoke_subagent_0",
                kind: "agent",
                status: "inProgress",
                title: "Responsive Breakpoint Auditor",
                data: {
                  toolCallId: "default_api:invoke_subagent_0",
                  kind: "agent",
                  tool: "task",
                  prompt: "Audit responsive breakpoints across pages",
                  rawInput: {
                    TypeName: "research",
                    Role: "Responsive Breakpoint Auditor",
                    Prompt: "Audit responsive breakpoints across pages",
                    Model: "inherit",
                  },
                },
              },
              rawPayload: {},
            });
            yield* offer({
              _tag: "ToolCallUpdated",
              toolCall: {
                toolCallId: "default_api:invoke_subagent_0",
                kind: "agent",
                status: "completed",
                title: "Responsive Breakpoint Auditor",
                data: {
                  toolCallId: "default_api:invoke_subagent_0",
                  kind: "agent",
                  tool: "task",
                  prompt: "Audit responsive breakpoints across pages",
                  rawInput: {
                    TypeName: "research",
                    Role: "Responsive Breakpoint Auditor",
                    Prompt: "Audit responsive breakpoints across pages",
                    Model: "inherit",
                  },
                  rawOutput: {
                    output: `Subagent launched successfully (conversation_id: ${outerConvId})`,
                  },
                },
              },
              rawPayload: {},
            });
            return { stopReason: "end_turn" as const };
          }),
        cancel: Effect.void,
        setModel: () => Effect.void,
        setConfigOption: () => Effect.succeed({ configOptions: [...SAMPLE_CONFIG_OPTIONS] }),
        setMode: () => Effect.succeed({}),
        reloadSession: () => Effect.succeed(true),
        getEvents: () => Stream.fromQueue(eventQueue),
        getConfigOptions: Effect.sync(() => [...SAMPLE_CONFIG_OPTIONS]),
        getAvailableCommands: Effect.succeed([]),
        getModeState: Effect.succeed({
          currentModeId: "default",
          availableModes: [{ id: "default", name: "Default" }],
        }),
        awaitLoadReplayReady: Effect.void,
        sessionUpdatesEnqueuedCount: Effect.sync(() => enqueuedCount),
        awaitExit: Effect.never,
        supportsSessionFork: Effect.succeed(false),
        supportsSessionRecovery: Effect.succeed(true),
        getSessionEpoch: () =>
          Effect.succeed({ generation: 1, activeSessionId: Option.some("root-agy-session-1") }),
        getPendingSessionNotificationCount: () => Effect.succeed(0),
        forkSession: () => Effect.die("unexpected fork"),
        closeSession: () => Effect.void,
        request: () => Effect.die("unexpected request"),
        notify: () => Effect.void,
      };

      const testLayer = makeAntigravityAcpAdapterLive({
        makeRuntime: () => Effect.succeed(mockRuntime),
        geminiConfigDir: tempRoot,
        subagentPollIntervalMs: 15,
      }).pipe(
        Layer.provideMerge(Layer.succeed(ServerConfig, TEST_SERVER_CONFIG)),
        Layer.provideMerge(NodeServices.layer),
      );

      const events: ProviderRuntimeEvent[] = [];
      await Effect.runPromise(
        Effect.gen(function* () {
          const adapter = yield* AntigravityAdapter;
          const collector = yield* Stream.runForEach(adapter.streamEvents, (event) =>
            Effect.sync(() => {
              events.push(event);
            }),
          ).pipe(Effect.forkChild);

          const threadId = ThreadId.makeUnsafe("thread-antigravity-subagent-tree");
          yield* adapter.startSession({
            threadId,
            provider: "antigravity",
            runtimeMode: "full-access",
            cwd: "/tmp/workspace",
            modelSelection: { provider: "antigravity", model: "gemini-4-argon" },
          });

          const turn = yield* adapter.sendTurn({
            threadId,
            input: "Audit responsive breakpoints",
            modelSelection: { provider: "antigravity", model: "gemini-4-argon" },
          });

          const outerSubagentId = scopeAntigravityRuntimeItemIdForTurn(
            turn.turnId,
            "default_api:invoke_subagent_0",
          );
          const nestedSubagentId = `${outerSubagentId}:nested:1:0`;

          // Wait until both the nested grandchild task and the outer subagent task complete.
          let guard = 0;
          while (
            !events.some(
              (e) =>
                e.type === "task.completed" && e.payload.taskId === "default_api:invoke_subagent_0",
            ) &&
            guard < 200
          ) {
            guard += 1;
            yield* Effect.sleep(15);
          }

          // 1. Root collab_agent_tool_call carries receiverThreadIds recognized by @saint/shared/subagents
          const rootCollabCompleted = events.find(
            (e) =>
              e.type === "item.completed" &&
              e.providerRefs === undefined &&
              e.payload.itemType === "collab_agent_tool_call",
          );
          expect(rootCollabCompleted).toBeDefined();
          if (rootCollabCompleted?.type === "item.completed") {
            const data = rootCollabCompleted.payload.data as Record<string, unknown>;
            expect(collectSubagentProviderThreadIds(data)).toEqual([outerSubagentId]);
            expect(data.nickname).toBe("Responsive Breakpoint Auditor");
            expect(data.agentType).toBe("research");
            expect(data.background).toBe(true);
            expect(data.agentId).toBe(outerConvId);
          }

          // 2. Outer child thread receives brief, reasoning, nested collab launch, full untruncated assistant text, and token usage
          const outerChildEvents = events.filter(
            (e) =>
              e.providerRefs?.providerThreadId === outerSubagentId &&
              e.providerRefs?.providerParentThreadId === "root-agy-session-1",
          );
          expect(
            outerChildEvents.some(
              (e) =>
                e.type === "item.completed" &&
                e.payload.itemType === "user_message" &&
                e.payload.detail === "Audit responsive breakpoints across pages",
            ),
          ).toBe(true);
          expect(
            outerChildEvents.some(
              (e) =>
                e.type === "content.delta" &&
                e.payload.streamKind === "assistant_text" &&
                e.payload.delta.includes("across all 10 breakpoints with nested verification"),
            ),
          ).toBe(true);
          expect(outerChildEvents.some((e) => e.type === "thread.token-usage.updated")).toBe(true);

          // 3. Outer child's nested `invoke_subagent` carries outerSubagentId in providerRefs so ingestion nests grandchild under outer child
          const nestedCollabLaunch = outerChildEvents.find(
            (e) => e.type === "item.completed" && e.payload.itemType === "collab_agent_tool_call",
          );
          expect(nestedCollabLaunch).toBeDefined();
          if (nestedCollabLaunch?.type === "item.completed") {
            const nestedData = nestedCollabLaunch.payload.data as Record<string, unknown>;
            expect(collectSubagentProviderThreadIds(nestedData)).toEqual([nestedSubagentId]);
            expect(nestedData.nickname).toBe("Mobile Navbar Checker");
          }
          expect(
            outerChildEvents.some(
              (e) =>
                e.type === "task.completed" &&
                e.payload.toolUseId === nestedSubagentId &&
                e.payload.status === "completed",
            ),
          ).toBe(true);

          // 4. Nested grandchild thread receives its own brief, read_file tool call, and final assistant text
          const nestedChildEvents = events.filter(
            (e) =>
              e.providerRefs?.providerThreadId === nestedSubagentId &&
              e.providerRefs?.providerParentThreadId === "root-agy-session-1",
          );
          expect(
            nestedChildEvents.some(
              (e) =>
                e.type === "content.delta" &&
                e.payload.streamKind === "assistant_text" &&
                e.payload.delta.includes("320px navbar verified clean"),
            ),
          ).toBe(true);

          // 5. Outer task.completed carries toolUseId === outerSubagentId so SubagentRunCard settles cleanly
          const outerTaskCompleted = events.find(
            (e) =>
              e.type === "task.completed" && e.payload.taskId === "default_api:invoke_subagent_0",
          );
          expect(outerTaskCompleted).toBeDefined();
          if (outerTaskCompleted?.type === "task.completed") {
            expect(outerTaskCompleted.payload.toolUseId).toBe(outerSubagentId);
            expect(outerTaskCompleted.payload.status).toBe("completed");
          }

          yield* adapter.stopSession(threadId);
          yield* Fiber.interrupt(collector);
        }).pipe(Effect.provide(testLayer)),
      );
    } finally {
      await nodeFs.rm(tempRoot, { recursive: true, force: true });
    }
  });

  it("extracts ask_question questions and update_steps checklists from Antigravity tool calls", () => {
    const questions = extractAntigravityAskQuestionToolQuestions({
      toolCallId: "call_ask_1",
      kind: "other",
      status: "pending",
      title: "Run ask_question",
      data: {
        rawInput: {
          questions: [
            {
              question: "Which Smart TV target?",
              options: ["Android TV (.apk)", "Tizen (.wgt)"],
              is_multi_select: false,
            },
            {
              question: "Extra features?",
              options: ["QR pairing", "Offline bundle"],
              is_multi_select: true,
            },
          ],
        },
      },
    });
    expect(questions).toEqual([
      {
        id: "q1",
        header: "Question 1",
        question: "Which Smart TV target?",
        options: [
          { label: "Android TV (.apk)", description: "Android TV (.apk)" },
          { label: "Tizen (.wgt)", description: "Tizen (.wgt)" },
        ],
        multiSelect: false,
      },
      {
        id: "q2",
        header: "Question 2",
        question: "Extra features?",
        options: [
          { label: "QR pairing", description: "QR pairing" },
          { label: "Offline bundle", description: "Offline bundle" },
        ],
        multiSelect: true,
      },
    ]);

    const plan = extractAntigravityUpdateStepsPlan({
      toolCallId: "call_steps_1",
      kind: "other",
      status: "completed",
      title: "Run update_steps",
      data: {
        rawInput: {
          steps: [
            { title: "Inspect repo", status: "done" },
            { title: "Patch adapter", status: "in_progress" },
            { title: "Run tests", status: "pending" },
          ],
        },
      },
    });
    expect(plan).toEqual({
      plan: [
        { step: "Inspect repo", status: "completed" },
        { step: "Patch adapter", status: "inProgress" },
        { step: "Run tests", status: "pending" },
      ],
    });
  });
});
