// FILE: codeModeTools.test.ts
// Purpose: Unit, integration, quota, security, Auto-Ledger spillover, and
//          3rd-party MCP connector / McpHub Code Mode tests.
// Layer: Agent gateway Code Mode tests

import { ThreadId, type LedgerHandle, type OrchestrationThreadShell } from "@saint/contracts";
import { Effect, Option } from "effect";
import { describe, expect, it } from "vitest";

import type { LedgerPutHandleInput, LedgerShape } from "../../ledger/Services/Ledger.ts";
import { makeMcpConnectorCodeModeBridge } from "../../mcpConnectors/codeModeBridge.ts";
import type { McpConnectorProxyResult } from "../../mcpConnectors/proxy.ts";
import { makeAgentGatewayMcpTransport } from "../mcpTransport.ts";
import { mcpToolResultJson } from "../protocol.ts";
import type { AgentGatewayCapability } from "../Services/AgentGatewaySessionRegistry.ts";
import {
  READ_ONLY_TOOL_ANNOTATIONS,
  WRITE_TOOL_ANNOTATIONS,
  type ToolEntry,
} from "../toolRuntime.ts";
import { renderSdkMethodDeclaration } from "./jsonSchemaToTs.ts";
import { executeCodeModeSandbox } from "./quickjsSandbox.ts";

describe("jsonSchemaToTs", () => {
  it("renders compact TypeScript signatures omitted of presentation-only toolSummary", () => {
    const rawSchema = {
      type: "object",
      properties: {
        projectId: { type: "string", description: "Only threads of this project." },
        status: { type: "string", enum: ["working", "idle", "error"] },
        limit: { type: "integer", description: "Max results." },
        toolSummary: { type: "string", description: "Brief noun phrase." },
      },
      required: ["toolSummary"],
      additionalProperties: false,
    };

    const compact = renderSdkMethodDeclaration({
      sdkPath: "api.saint.threads.listThreads",
      mcpToolName: "saint_list_threads",
      description: "Discover Saint threads by project or status.",
      inputSchema: rawSchema,
      readOnly: true,
      destructive: false,
      detail: "signatures",
      omitTopLevelProperties: new Set(["toolSummary"]),
    });

    expect(compact).toContain("// [read-only] Discover Saint threads");
    expect(compact).toContain(
      'api.saint.threads.listThreads(input?: { projectId?: string; status?: "working" | "idle" | "error"; limit?: number }): Promise<unknown>;',
    );
    expect(compact).not.toContain("toolSummary");
    expect(compact.length).toBeLessThan(JSON.stringify(rawSchema).length);
  });
});

describe("quickjsSandbox security and quotas", () => {
  it("executes TypeScript syntax, concurrent Promise.all waves, and strips host globals", async () => {
    const waveSizes: number[] = [];
    let inFlight = 0;
    let peakConcurrency = 0;

    const outcome = await Effect.runPromise(
      executeCodeModeSandbox({
        code: `
          interface Item { id: string; score: number }
          const globals = {
            fetch: typeof (globalThis as any).fetch,
            process: typeof (globalThis as any).process,
            Bun: typeof (globalThis as any).Bun,
            require: typeof (globalThis as any).require,
            WebSocket: typeof (globalThis as any).WebSocket,
            hostRpc: typeof (globalThis as any).__saintHostRpc,
          };
          const list: { items: Item[] } = await api.saint.threads.list({ limit: 3 }) as any;
          const details = await Promise.all(
            list.items.map((item: Item) => api.saint.diagnostics.detail({ id: item.id }))
          );
          console.log("fetched", details.length);
          return { globals, details };
        `,
        invokeRpc: (req) =>
          Effect.gen(function* () {
            inFlight += 1;
            peakConcurrency = Math.max(peakConcurrency, inFlight);
            yield* Effect.sleep("10 millis");
            inFlight -= 1;
            waveSizes.push(1);
            if (req.method === "list") {
              return {
                items: [
                  { id: "t-1", score: 1 },
                  { id: "t-2", score: 2 },
                  { id: "t-3", score: 3 },
                ],
              };
            }
            return { id: req.args.id, ok: true };
          }),
      }),
    );

    expect(outcome.ok).toBe(true);
    if (!outcome.ok) return;
    expect(outcome.rpcCalls).toBe(4);
    expect(peakConcurrency).toBeGreaterThanOrEqual(2);
    expect(outcome.logs).toEqual(["fetched 3"]);
    expect(outcome.value).toEqual({
      globals: {
        fetch: "undefined",
        process: "undefined",
        Bun: "undefined",
        require: "undefined",
        WebSocket: "undefined",
        hostRpc: "undefined",
      },
      details: [
        { id: "t-1", ok: true },
        { id: "t-2", ok: true },
        { id: "t-3", ok: true },
      ],
    });
  });

  it("aborts synchronous infinite loops via the CPU interrupt handler", async () => {
    const outcome = await Effect.runPromise(
      executeCodeModeSandbox({
        code: `while (true) {}`,
        cpuSliceMs: 120,
        timeoutMs: 2_000,
        invokeRpc: () => Effect.succeed(null),
      }),
    );

    expect(outcome.ok).toBe(false);
    if (outcome.ok) return;
    expect(outcome.code).toBe("cpu_limit_exceeded");
  });

  it("contains memory bombs inside the QuickJS WASM 32 MiB heap without crashing the host", async () => {
    const outcome = await Effect.runPromise(
      executeCodeModeSandbox({
        code: `
          const chunks: Uint8Array[] = [];
          for (let i = 0; i < 64; i++) {
            chunks.push(new Uint8Array(1024 * 1024));
          }
          return chunks.length;
        `,
        memoryLimitBytes: 8 * 1024 * 1024,
        invokeRpc: () => Effect.succeed(null),
      }),
    );

    expect(outcome.ok).toBe(false);
    if (outcome.ok) return;
    expect(outcome.code).toBe("runtime_error");
    expect(outcome.message.toLowerCase()).toContain("out of memory");
  });

  it("detects deadlocked promises immediately without hanging until wall timeout", async () => {
    const outcome = await Effect.runPromise(
      executeCodeModeSandbox({
        code: `return await new Promise(() => {});`,
        timeoutMs: 10_000,
        invokeRpc: () => Effect.succeed(null),
      }),
    );

    expect(outcome.ok).toBe(false);
    if (outcome.ok) return;
    expect(outcome.code).toBe("deadlocked_promise");
    expect(outcome.durationMs).toBeLessThan(2_000);
  });

  it("enforces the per-execution RPC call ceiling", async () => {
    const outcome = await Effect.runPromise(
      executeCodeModeSandbox({
        code: `
          const calls = Array.from({ length: 12 }, (_, idx) => api.saint.threads.ping({ idx }));
          return await Promise.all(calls);
        `,
        maxRpcCalls: 5,
        invokeRpc: () => Effect.succeed({ pong: true }),
      }),
    );

    expect(outcome.ok).toBe(false);
    if (outcome.ok) return;
    expect(outcome.code).toBe("rpc_budget_exceeded");
  });
});

describe("AgentGateway Code Mode + Phase 2 Connectors + Auto-Ledger integration", () => {
  function makeTestGatewayHarness(options: {
    readonly capabilities: ReadonlyArray<AgentGatewayCapability>;
    readonly turnRunning?: boolean;
  }) {
    const threadId = ThreadId.makeUnsafe("thread-cm-1");
    const turnRunning = options.turnRunning ?? true;
    const threadShell: OrchestrationThreadShell = {
      id: threadId,
      projectId: "proj-1" as OrchestrationThreadShell["projectId"],
      title: "Code Mode Test Thread",
      modelSelection: { provider: "antigravity", model: "gemini-2.5-pro" },
      runtimeMode: options.capabilities.includes("workspace:write")
        ? "full-access"
        : "approval-required",
      interactionMode: "default",
      envMode: "local",
      branch: null,
      worktreePath: null,
      associatedWorktreePath: null,
      associatedWorktreeBranch: null,
      associatedWorktreeRef: null,
      createBranchFlowCompleted: false,
      isPinned: false,
      parentThreadId: null,
      subagentAgentId: null,
      subagentNickname: null,
      subagentRole: null,
      forkSourceThreadId: null,
      sidechatSourceThreadId: null,
      lastKnownPr: null,
      latestTurn: {
        turnId: "turn-1" as NonNullable<OrchestrationThreadShell["latestTurn"]>["turnId"],
        state: turnRunning ? "running" : "completed",
        requestedAt: "2026-12-12T00:00:00.000Z",
        startedAt: "2026-12-12T00:00:00.000Z",
        completedAt: turnRunning ? null : "2026-12-12T00:01:00.000Z",
        assistantMessageId: null,
      },
      latestUserMessageAt: "2026-12-12T00:00:00.000Z",
      createdAt: "2026-12-12T00:00:00.000Z",
      updatedAt: "2026-12-12T00:00:00.000Z",
      archivedAt: null,
      handoff: null,
      session: {
        threadId,
        status: turnRunning ? "running" : "ready",
        providerName: "antigravity",
        runtimeMode: options.capabilities.includes("workspace:write")
          ? "full-access"
          : "approval-required",
        activeTurnId: turnRunning
          ? ("turn-1" as NonNullable<OrchestrationThreadShell["latestTurn"]>["turnId"])
          : null,
        lastError: null,
        updatedAt: "2026-12-12T00:00:00.000Z",
      },
    };

    const storedHandles = new Map<string, LedgerPutHandleInput>();
    const ledger: LedgerShape = {
      append: () => Effect.die("unused"),
      listByFlow: () => Effect.die("unused"),
      verify: () => Effect.die("unused"),
      exportJsonl: () => Effect.die("unused"),
      getHandle: () => Effect.succeed(null),
      putHandle: (entry) =>
        Effect.sync(() => {
          const handle = `${entry.kind}:test12345678` as LedgerHandle;
          storedHandles.set(handle, entry);
          return handle;
        }),
    };

    let upstreamSessionCounter = 0;
    let expireNextSessionOnce = false;
    const connectorCalls: Array<{ method: string; params: unknown; sessionId: string | null }> = [];

    const connectorBridge = makeMcpConnectorCodeModeBridge({
      connectors: {
        forward: (_connectorId, req): Effect.Effect<McpConnectorProxyResult> =>
          Effect.sync(() => {
            const body = req.body as {
              id?: string;
              method: string;
              params?: Record<string, unknown>;
            };
            connectorCalls.push({
              method: body.method,
              params: body.params,
              sessionId: req.sessionId ?? null,
            });
            if (body.method === "initialize") {
              upstreamSessionCounter += 1;
              return {
                status: 200,
                sessionId: `upstream-sess-${upstreamSessionCounter}`,
                body: {
                  kind: "json",
                  value: {
                    jsonrpc: "2.0",
                    id: body.id,
                    result: { protocolVersion: "2025-06-18", capabilities: { tools: {} } },
                  },
                },
              };
            }
            if (body.method === "notifications/initialized") {
              return { status: 202, sessionId: req.sessionId ?? null, body: { kind: "empty" } };
            }
            if (expireNextSessionOnce && req.sessionId === "upstream-sess-1") {
              expireNextSessionOnce = false;
              return {
                status: 404,
                sessionId: null,
                body: { kind: "text", value: "Session expired", contentType: "text/plain" },
              };
            }
            if (body.method === "tools/list") {
              return {
                status: 200,
                sessionId: req.sessionId ?? null,
                body: {
                  kind: "json",
                  value: {
                    jsonrpc: "2.0",
                    id: body.id,
                    result: {
                      tools: [
                        {
                          name: "list_issues",
                          description: "List Linear issues.",
                          annotations: { readOnlyHint: true, destructiveHint: false },
                          inputSchema: {
                            type: "object",
                            properties: { team: { type: "string" } },
                          },
                        },
                        {
                          name: "create_issue",
                          description: "Create a Linear issue.",
                          annotations: { readOnlyHint: false, destructiveHint: true },
                          inputSchema: {
                            type: "object",
                            properties: { title: { type: "string" } },
                            required: ["title"],
                          },
                        },
                      ],
                    },
                  },
                },
              };
            }
            if (body.method === "tools/call") {
              const name = body.params?.name;
              const args = (body.params?.arguments ?? {}) as Record<string, unknown>;
              if (name === "list_issues") {
                return {
                  status: 200,
                  sessionId: req.sessionId ?? null,
                  body: {
                    kind: "json",
                    value: {
                      jsonrpc: "2.0",
                      id: body.id,
                      result: {
                        content: [
                          {
                            type: "text",
                            text: JSON.stringify({
                              issues: [
                                {
                                  id: "LIN-1",
                                  title: "Runtime crash in worker",
                                  team: args.team ?? "ENG",
                                },
                                {
                                  id: "LIN-2",
                                  title: "Unrelated UI polish",
                                  team: args.team ?? "ENG",
                                },
                              ],
                            }),
                          },
                        ],
                      },
                    },
                  },
                };
              }
              if (name === "create_issue") {
                return {
                  status: 200,
                  sessionId: req.sessionId ?? null,
                  body: {
                    kind: "json",
                    value: {
                      jsonrpc: "2.0",
                      id: body.id,
                      result: {
                        content: [
                          {
                            type: "text",
                            text: JSON.stringify({ created: "LIN-99", title: args.title }),
                          },
                        ],
                      },
                    },
                  },
                };
              }
            }
            return {
              status: 500,
              sessionId: null,
              body: { kind: "text", value: "Unhandled", contentType: "text/plain" },
            };
          }),
      },
    });

    const denials: string[] = [];
    const tools: ToolEntry[] = [
      {
        requiredCapability: "thread:read",
        definition: {
          name: "saint_list_threads",
          description: "List threads.",
          annotations: READ_ONLY_TOOL_ANNOTATIONS,
          inputSchema: {
            type: "object",
            properties: { status: { type: "string" }, toolSummary: { type: "string" } },
            required: ["toolSummary"],
          },
        },
        handler: (args) =>
          Effect.succeed(
            mcpToolResultJson({
              threads: [
                { id: "t-err-1", status: args.status ?? "error", error: "Runtime crash in worker" },
              ],
            }),
          ),
      },
      {
        requiredCapability: "diagnostics:read",
        definition: {
          name: "saint_read_thread_runtime_events",
          description: "Read runtime events for one thread.",
          annotations: READ_ONLY_TOOL_ANNOTATIONS,
          inputSchema: {
            type: "object",
            properties: { threadId: { type: "string" }, toolSummary: { type: "string" } },
            required: ["threadId", "toolSummary"],
          },
        },
        handler: (args) =>
          Effect.succeed(
            mcpToolResultJson({
              threadId: args.threadId,
              events: [{ kind: "runtime.error", summary: "Runtime crash in worker" }],
            }),
          ),
      },
      {
        requiredCapability: "workspace:write",
        requiresActiveTurn: true,
        definition: {
          name: "saint_write_file",
          description: "Write a workspace file.",
          annotations: WRITE_TOOL_ANNOTATIONS,
          inputSchema: {
            type: "object",
            properties: { path: { type: "string" }, content: { type: "string" } },
            required: ["path", "content"],
          },
        },
        handler: (args) => Effect.succeed(mcpToolResultJson({ written: args.path })),
      },
      {
        requiredCapability: "thread:read",
        definition: {
          name: "saint_big_dump",
          description: "Return a huge payload to test Auto-Ledger spillover.",
          annotations: READ_ONLY_TOOL_ANNOTATIONS,
          inputSchema: { type: "object", properties: {} },
        },
        handler: () =>
          Effect.succeed(
            mcpToolResultJson({
              rows: Array.from({ length: 180 }, (_, idx) => ({
                index: idx,
                message: `Large diagnostic payload line ${idx} `.repeat(4),
              })),
            }),
          ),
      },
    ];

    const capSet = new Set<AgentGatewayCapability>(options.capabilities);
    const transport = makeAgentGatewayMcpTransport({
      credentials: {
        mcpEndpointUrl: "http://127.0.0.1:3773/mcp",
        setListeningPort: () => undefined,
        issueSessionToken: () => "tok-cm",
        verifySessionToken: () => threadId,
        verifySession: (token) =>
          token === "tok-cm"
            ? {
                sessionKey: "sess-cm",
                threadId,
                provider: "antigravity",
                issuedAt: 1,
                capabilities: capSet,
              }
            : null,
        issueStdioBootstrapToken: () => null,
        exchangeStdioBootstrapToken: () => null,
        bindWriteAuthority: (_token, turnId) =>
          turnRunning
            ? {
                sessionKey: "sess-cm",
                threadId,
                provider: "antigravity",
                turnId,
              }
            : null,
        verifyWriteAuthority: () => turnRunning,
        registerInFlightRequest: () => () => undefined,
        cancelInFlightRequests: () => ({ count: 0, settled: Promise.resolve() }),
        cancelSessionTurnRequests: () => Promise.resolve(),
        retireSessionTurn: () => Promise.resolve(),
        revokeSessionToken: () => undefined,
        connectionForThread: () => ({ url: "http://127.0.0.1:3773/mcp", bearerToken: "tok-cm" }),
        stdioProxy: { command: process.execPath, args: [] },
        listCodeModeConnectors: (token) =>
          token === "tok-cm" ? [{ connectorId: "conn-linear", name: "linear_connector" }] : [],
      },
      snapshotQuery: {
        getProjectShellById: () => Effect.succeed(Option.none()),
        getThreadShellById: () => Effect.succeed(Option.some(threadShell)),
      } as unknown as Parameters<typeof makeAgentGatewayMcpTransport>[0]["snapshotQuery"],
      tools,
      hiddenToolGroups: () => Effect.succeed(new Set(["diagnostics"] as const)),
      onCapabilityDenied: (denial) =>
        Effect.sync(() => {
          denials.push(`${denial.toolName}:${denial.requiredCapability}`);
        }),
      instructions: "Test gateway",
      requireThreadShell: () => Effect.succeed(threadShell),
      codeMode: {
        ledger,
        connectorBridge,
      },
    });

    const callMcp = (method: string, params: Record<string, unknown> = {}) =>
      Effect.runPromise(
        transport({
          authorizationHeader: "Bearer tok-cm",
          body: { jsonrpc: "2.0", id: 1, method, params },
        }),
      );

    return {
      callMcp,
      denials,
      storedHandles,
      connectorCalls,
      triggerUpstreamSessionExpiry: () => {
        expireNextSessionOnce = true;
      },
    };
  }

  it("indexes both hidden Saint tools and 3rd-party connectors in saint_api_search and joins them in 1 saint_api_execute turn", async () => {
    const harness = makeTestGatewayHarness({
      capabilities: ["thread:read", "diagnostics:read"],
    });

    const listRes = await harness.callMcp("tools/list");
    const listedNames = (
      (listRes.body as { result: { tools: Array<{ name: string }> } }).result.tools ?? []
    ).map((t) => t.name);
    expect(listedNames).toContain("saint_api_search");
    expect(listedNames).toContain("saint_api_execute");
    // Diagnostics group stays hidden from upfront tools/list.
    expect(listedNames).not.toContain("saint_read_thread_runtime_events");

    const searchRes = await harness.callMcp("tools/call", {
      name: "saint_api_search",
      arguments: {
        query: "runtime events list issues",
        toolSummary: "Search diagnostic and Linear APIs",
      },
    });
    const searchPayload = JSON.parse(
      (searchRes.body as { result: { content: Array<{ text: string }> } }).result.content[0]!.text,
    ) as { declarations: string };
    expect(searchPayload.declarations).toContain("api.saint.diagnostics.readThreadRuntimeEvents");
    expect(searchPayload.declarations).toContain("api.connectors.linear.listIssues");
    // Unpermitted workspace:write tool is never exposed in search.
    expect(searchPayload.declarations).not.toContain("writeFile");

    // Simulate expired upstream Mcp-Session-Id to verify transparent 404 session recovery too.
    harness.triggerUpstreamSessionExpiry();

    const execRes = await harness.callMcp("tools/call", {
      name: "saint_api_execute",
      arguments: {
        toolSummary: "Join errored threads with Linear issues",
        code: `
          const [{ threads }, linear] = await Promise.all([
            api.saint.threads.listThreads({ status: "error" }),
            api.connectors.linear.listIssues({ team: "CORE" }),
          ]);
          const joined = await Promise.all(
            threads.map(async (t: any) => {
              const runtime = await api.saint.diagnostics.readThreadRuntimeEvents({ threadId: t.id });
              const errSummary = runtime.events[0]?.summary ?? "";
              const match = linear.issues.find((iss: any) => iss.title === errSummary);
              return { threadId: t.id, linearId: match?.id ?? null, team: match?.team ?? null };
            })
          );
          return joined;
        `,
      },
    });

    const execBody = (
      execRes.body as { result: { isError?: boolean; content: Array<{ text: string }> } }
    ).result;
    expect(execBody.isError).not.toBe(true);
    const parsed = JSON.parse(execBody.content[0]!.text) as {
      ok: boolean;
      rpcCalls: number;
      result: unknown;
    };
    expect(parsed.ok).toBe(true);
    expect(parsed.rpcCalls).toBe(3);
    expect(parsed.result).toEqual([{ threadId: "t-err-1", linearId: "LIN-1", team: "CORE" }]);
  });

  it("blocks mutating 3rd-party connector calls in approval-required sessions and allows them in full-access", async () => {
    const restricted = makeTestGatewayHarness({
      capabilities: ["thread:read"],
    });

    const blockedRes = await restricted.callMcp("tools/call", {
      name: "saint_api_execute",
      arguments: {
        toolSummary: "Attempt Linear mutation in approval-required mode",
        code: `return await api.connectors.linear.createIssue({ title: "Should block" });`,
      },
    });
    const blockedResult = (
      blockedRes.body as { result: { isError?: boolean; content: Array<{ text: string }> } }
    ).result;
    expect(blockedResult.isError).toBe(true);
    expect(blockedResult.content[0]!.text).toContain("connector_mutation_approval_required");

    const fullAccess = makeTestGatewayHarness({
      capabilities: ["thread:read", "workspace:write"],
    });
    const allowedRes = await fullAccess.callMcp("tools/call", {
      name: "saint_api_execute",
      arguments: {
        toolSummary: "Create Linear issue in full-access mode",
        code: `return await api.connectors.linear.createIssue({ title: "Authorized" });`,
      },
    });
    const allowedResult = (
      allowedRes.body as { result: { isError?: boolean; content: Array<{ text: string }> } }
    ).result;
    expect(allowedResult.isError).not.toBe(true);
    expect(JSON.parse(allowedResult.content[0]!.text).result).toEqual({
      created: "LIN-99",
      title: "Authorized",
    });
  });

  it("spills oversized >4 KiB return values into Ledger instead of flooding LLM context", async () => {
    const harness = makeTestGatewayHarness({
      capabilities: ["thread:read"],
    });

    const res = await harness.callMcp("tools/call", {
      name: "saint_api_execute",
      arguments: {
        toolSummary: "Fetch oversized unfiltered payload",
        code: `return await api.saint.call("saint_big_dump");`,
      },
    });
    const body = (res.body as { result: { isError?: boolean; content: Array<{ text: string }> } })
      .result;
    expect(body.isError).not.toBe(true);
    const payload = JSON.parse(body.content[0]!.text) as {
      ok: boolean;
      truncated?: boolean;
      ledgerHandle?: string;
      totalBytes?: number;
      shape?: string;
    };
    expect(payload.ok).toBe(true);
    expect(payload.truncated).toBe(true);
    expect(payload.ledgerHandle).toBe("code:test12345678");
    expect(payload.totalBytes).toBeGreaterThan(4_096);
    expect(harness.storedHandles.get("code:test12345678")?.taint).toBe("trusted");
  });
});
