import { ThreadId, type OrchestrationThreadShell } from "@saint/contracts";
import { Cause, Deferred, Effect, Exit, Fiber, Option } from "effect";

import type { ProjectionSnapshotQueryShape } from "../orchestration/Services/ProjectionSnapshotQuery.ts";
import type { AgentGatewayShape } from "./Services/AgentGateway.ts";
import type { AgentGatewayCredentialsShape } from "./Services/AgentGatewayCredentials.ts";
import type { AgentGatewayCapability } from "./Services/AgentGatewaySessionRegistry.ts";
import { CurrentClientScope } from "../clientScope.ts";
import type { LedgerShape } from "../ledger/Services/Ledger.ts";
import type { McpConnectorCodeModeBridge } from "../mcpConnectors/codeModeBridge.ts";
import { makeCodeModeTools } from "./codeMode/codeModeTools.ts";
import { SAINT_API_EXECUTE_TOOL, SAINT_API_SEARCH_TOOL } from "./codeMode/sdkCatalog.ts";
import { extractBearerToken } from "./bearerToken.ts";
import {
  buildMcpInitializeResult,
  jsonRpcError,
  jsonRpcResult,
  JSON_RPC_INVALID_PARAMS,
  JSON_RPC_INVALID_REQUEST,
  JSON_RPC_METHOD_NOT_FOUND,
  mcpToolResultError,
  mcpToolResultJson,
  parseMcpMessage,
  type JsonRpcId,
  type JsonRpcRequest,
} from "./protocol.ts";
import { sanitizeToolInputSchema } from "./sanitizeToolInputSchema.ts";
import {
  filterToolsByCapability,
  GatewayToolError,
  gatewayToolErrorResult,
  type ToolContext,
  type ToolEntry,
} from "./toolRuntime.ts";
import { errorText } from "./toolInput.ts";
import {
  isSaintToolGroup,
  SAINT_TOOL_DISPATCH_TOOL,
  SAINT_TOOL_GROUP_SUMMARIES,
  SAINT_TOOL_GROUPS,
  SAINT_TOOLS_INDEX_TOOL,
  saintToolGroupFor,
  type SaintToolGroup,
} from "./toolDisclosure.ts";

const MCP_MAX_BATCH_MESSAGES = 50;
const NO_HIDDEN_TOOL_GROUPS: ReadonlySet<SaintToolGroup> = new Set();

const SAINT_TOOLS_INDEX_DEFINITION: ToolEntry["definition"] = {
  name: SAINT_TOOLS_INDEX_TOOL,
  description: `List Saint tools that are not loaded directly (${SAINT_TOOL_GROUPS.join(", ")}). Without arguments returns each group and its tool names; with group returns each tool's exact description and input schema. Call them with ${SAINT_TOOL_DISPATCH_TOOL}.`,
  inputSchema: {
    type: "object",
    properties: {
      group: { type: "string", enum: [...SAINT_TOOL_GROUPS], description: "Group to describe." },
    },
    additionalProperties: false,
  },
  annotations: {
    title: "Saint tool index",
    readOnlyHint: true,
    destructiveHint: false,
    idempotentHint: true,
    openWorldHint: false,
  },
};

const SAINT_TOOL_DISPATCH_DEFINITION: ToolEntry["definition"] = {
  name: SAINT_TOOL_DISPATCH_TOOL,
  description: `Call a Saint tool listed by ${SAINT_TOOLS_INDEX_TOOL}: pass its exact name and arguments matching its schema. Permissions, approvals, and active-turn checks are the same as a direct call.`,
  inputSchema: {
    type: "object",
    properties: {
      name: { type: "string", description: `Exact tool name from ${SAINT_TOOLS_INDEX_TOOL}.` },
      arguments: { type: "object", description: "Arguments matching that tool's input schema." },
    },
    required: ["name"],
    additionalProperties: false,
  },
  annotations: {
    title: "Saint tool call",
    readOnlyHint: false,
    destructiveHint: false,
    idempotentHint: false,
    openWorldHint: false,
  },
};

type McpJsonRpcResponse = Record<string, unknown>;

type McpResponseSlot =
  | { readonly kind: "immediate"; readonly response: McpJsonRpcResponse }
  | {
      readonly kind: "request";
      readonly fiber: Fiber.Fiber<McpJsonRpcResponse, never>;
    }
  | { readonly kind: "none" };

function asRecord(value: unknown): Record<string, unknown> | null {
  return value !== null && typeof value === "object" && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : null;
}

function invalidRequestResponse(
  status: number,
  message: string,
  id: JsonRpcId = null,
): { readonly status: number; readonly body: McpJsonRpcResponse } {
  return {
    status,
    body: jsonRpcError(id, JSON_RPC_INVALID_REQUEST, message),
  };
}

/**
 * Authority 401s: the credential itself is unusable, so there is no tool call
 * to deny and `onCapabilityDenied` must never fire from these paths. Each body
 * carries a machine-readable `data.code` plus the retry rule in prose:
 *
 * - `revoked-token`: missing, revoked, or invalid credential. Do not retry
 *   with the same token; revoke the lease and re-lease a fresh session.
 * - `thread-gone`: the bearer names a thread that no longer exists. Do not
 *   retry; the thread is gone for good.
 * - `provider-mismatch`: a live thread owned by another provider session. Do
 *   not retry with this token; re-lease ownership before calling again.
 */
type AgentGatewayAuthorityFailureCode = "revoked-token" | "thread-gone" | "provider-mismatch";

function invalidSessionResponse(
  code: AgentGatewayAuthorityFailureCode,
  message: string,
  retry: "reauthenticate" | "do-not-retry" | "re-lease",
): { readonly status: number; readonly body: McpJsonRpcResponse } {
  return {
    status: 401,
    body: {
      ...jsonRpcError(null, JSON_RPC_INVALID_REQUEST, message),
      // jsonRpcError shapes only code/message; the structured detail rides in
      // `data` beside them rather than in a second error convention.
      data: { code, retry },
    },
  };
}

function requestIdKey(id: JsonRpcId): string {
  return `${typeof id}:${String(id)}`;
}

export function makeAgentGatewayMcpTransport(input: {
  readonly credentials: AgentGatewayCredentialsShape;
  readonly snapshotQuery: ProjectionSnapshotQueryShape;
  /** A server shared by several desktops: tools act for the desktop owning the caller's project. */
  readonly clientScoped?: boolean | undefined;
  readonly tools: ReadonlyArray<ToolEntry>;
  readonly instructions: string;
  readonly requireThreadShell: (
    threadId: string,
  ) => Effect.Effect<OrchestrationThreadShell, unknown>;
  // Lets the gateway surface a capability denial to the user (e.g. as a thread
  // activity). Must not fail; the denial response is returned regardless.
  // Fires only for tool-call denials — never for authority 401s, which carry
  // their own structured retry detail instead.
  readonly onCapabilityDenied?: (denial: {
    readonly toolName: string;
    readonly requiredCapability: string;
    readonly callerThreadId: string;
    readonly callerTurnId: string | null;
  }) => Effect.Effect<void>;
  /**
   * Names the computer tool family from the unfiltered input.tools catalog so
   * a caller whose session was never granted computer control still gets a
   * capability_denied (plus the denial hook) when it calls one by name —
   * instead of an Unknown-tool error — even when that tool is absent from the
   * served catalog. Entirely-unknown names still stay INVALID_PARAMS.
   * Mirrors onCapabilityDenied: the call site owns the family (and its
   * capability value); the transport stays generic.
   */
  readonly isComputerToolName?: (toolName: string) => boolean;
  readonly computerControlCapability?: AgentGatewayCapability;
  /**
   * Policy check (Aegis/Cedar) after the capability check and before the handler runs.
   * A refusal comes back to the agent as `capability_denied` with the reason.
   */
  readonly authorizeToolCall?: (call: {
    readonly toolName: string;
    readonly callerThreadId: string;
  }) => Effect.Effect<{ readonly allowed: boolean; readonly reason: string }>;
  /**
   * Tool groups this caller does not see in `tools/list`. Hidden tools stay
   * callable through `saint_tool_call`, which re-enters the ordinary
   * `tools/call` path, so capability, active-turn, approval and policy checks
   * are identical to a direct call. Omitted: every permitted tool is listed.
   */
  readonly hiddenToolGroups?: (
    context: Omit<ToolContext, "jsonRpcRequestId">,
  ) => Effect.Effect<ReadonlySet<SaintToolGroup>>;
  /**
   * Optional advisory text appended to a successful tool call result when the
   * caller thread's context window crosses FORK_CONTINUE_CONTEXT_THRESHOLD.
   * Must not fail; returns null when no hint should be emitted.
   */
  readonly resolveContextPressureHint?: (call: {
    readonly toolName: string;
    readonly context: Omit<ToolContext, "jsonRpcRequestId">;
  }) => Effect.Effect<string | null>;
  /**
   * Enables Saint Code Mode (`saint_api_search` + `saint_api_execute`) over the
   * caller's permitted gateway catalog and session-pinned MCP connectors.
   */
  readonly codeMode?:
    | {
        readonly ledger?: LedgerShape | undefined;
        readonly connectorBridge?: McpConnectorCodeModeBridge | undefined;
      }
    | undefined;
}): AgentGatewayShape["handleMcpPost"] {
  const toolsByName = new Map(input.tools.map((tool) => [tool.definition.name, tool]));
  // The catalog is immutable after construction, so the sanitized `tools/list`
  // definitions (a recursive schema walk plus JSON clone per tool) are computed
  // once here instead of on every request.
  const servedDefinitionByToolName = new Map<string, ToolEntry["definition"]>();
  for (const tool of input.tools) {
    servedDefinitionByToolName.set(tool.definition.name, {
      ...tool.definition,
      // SAFETY: ToolEntry.inputSchema is typed Record<string, unknown>; the sanitizer
      // returns a fresh object for object input, so this restores the static type.
      inputSchema: sanitizeToolInputSchema(tool.definition.inputSchema) as Record<string, unknown>,
    });
  }
  const servedDefinition = (tool: ToolEntry): ToolEntry["definition"] =>
    servedDefinitionByToolName.get(tool.definition.name) ?? {
      ...tool.definition,
      inputSchema: sanitizeToolInputSchema(tool.definition.inputSchema) as Record<string, unknown>,
    };
  const permittedTools = (context: Omit<ToolContext, "jsonRpcRequestId">) =>
    filterToolsByCapability(input.tools, context.callerCapabilities)
      // Discovery-only tools stay callable by exact name — toolsByName
      // is built from the unfiltered catalog — but do not advertise.
      .filter((tool) => tool.discoveryOnly !== true);
  const hiddenGroupsFor = (context: Omit<ToolContext, "jsonRpcRequestId">) =>
    input.hiddenToolGroups
      ? input.hiddenToolGroups(context)
      : Effect.succeed(NO_HIDDEN_TOOL_GROUPS);
  const describeTools = (args: Record<string, unknown>, permitted: ReadonlyArray<ToolEntry>) => {
    if (args.group === undefined) {
      return mcpToolResultJson({
        groups: SAINT_TOOL_GROUPS.flatMap((group) => {
          const tools = permitted
            .filter((tool) => saintToolGroupFor(tool.definition.name) === group)
            .map((tool) => tool.definition.name);
          return tools.length === 0
            ? []
            : [{ group, summary: SAINT_TOOL_GROUP_SUMMARIES[group], tools }];
        }),
        next: `Call ${SAINT_TOOLS_INDEX_TOOL} with {group} for exact schemas, then ${SAINT_TOOL_DISPATCH_TOOL} {name, arguments}.`,
      });
    }
    if (!isSaintToolGroup(args.group)) {
      return mcpToolResultError(`Unknown group. Use one of: ${SAINT_TOOL_GROUPS.join(", ")}.`);
    }
    const group = args.group;
    return mcpToolResultJson({
      group,
      tools: permitted
        .filter((tool) => saintToolGroupFor(tool.definition.name) === group)
        .map((tool) => {
          const definition = servedDefinition(tool);
          return {
            name: definition.name,
            description: definition.description,
            inputSchema: definition.inputSchema,
          };
        }),
    });
  };
  const executeCatalogTool = (
    tool: ToolEntry,
    toolName: string,
    args: Record<string, unknown>,
    context: Omit<ToolContext, "jsonRpcRequestId">,
    requestId: JsonRpcId,
  ): Effect.Effect<ReturnType<typeof mcpToolResultError>> =>
    Effect.gen(function* () {
      const readCallerAuthorityError = () =>
        context.assertCallerTurnActive().pipe(
          Effect.match({
            onFailure: (error) => error,
            onSuccess: () => null,
          }),
        );
      // Turn-active first: an inactive turn reports the authority error
      // and never fires the denial hook, even for a tool whose capability
      // the caller also lacks.
      if (tool.requiresActiveTurn) {
        const authorityError = yield* readCallerAuthorityError();
        if (authorityError !== null) {
          return gatewayToolErrorResult(authorityError);
        }
      }
      const requiredCapability = tool.requiredCapability;
      if (!context.callerCapabilities.has(requiredCapability)) {
        if (input.onCapabilityDenied) {
          yield* input.onCapabilityDenied({
            toolName,
            requiredCapability,
            callerThreadId: context.callerThreadId,
            callerTurnId: context.callerTurnId,
          });
        }
        return gatewayToolErrorResult(
          new GatewayToolError(
            "capability_denied",
            `This provider session is not authorized for ${requiredCapability}.`,
            { requiredCapability },
          ),
        );
      }
      if (input.authorizeToolCall) {
        const verdict = yield* input.authorizeToolCall({
          toolName,
          callerThreadId: context.callerThreadId,
        });
        if (!verdict.allowed) {
          return gatewayToolErrorResult(
            new GatewayToolError("capability_denied", verdict.reason, { policy: "aegis" }),
          );
        }
      }
      const invocationContext: ToolContext = {
        ...context,
        jsonRpcRequestId: requestId,
      };
      return yield* Effect.suspend(() => tool.handler(args, invocationContext)).pipe(
        Effect.catchDefect((defect) => Effect.succeed(mcpToolResultError(errorText(defect)))),
      );
    });

  const codeModeRuntime = input.codeMode
    ? (() => {
        const connectorBridge = input.codeMode.connectorBridge;
        const tools = makeCodeModeTools<ToolContext>({
          resolveSaintTools: (ctx) =>
            Effect.succeed(
              permittedTools(ctx).map((tool) => ({
                definition: servedDefinition(tool),
                invoke: (innerArgs, innerCtx) =>
                  executeCatalogTool(
                    tool,
                    tool.definition.name,
                    innerArgs,
                    innerCtx,
                    innerCtx.jsonRpcRequestId,
                  ),
              })),
            ),
          ...(connectorBridge
            ? {
                resolveConnectors: (ctx) => connectorBridge.loadCatalog(ctx.callerConnectors ?? []),
                invokeConnectorTool: ({ entry, args: connectorArgs }) =>
                  entry.connectorId && entry.serverName
                    ? connectorBridge.callTool({
                        connectorId: entry.connectorId,
                        serverName: entry.serverName,
                        toolName: entry.mcpToolName,
                        args: connectorArgs,
                      })
                    : Effect.fail(new Error("Missing connector registration metadata.")),
              }
            : {}),
          canMutateConnectors: (ctx) => ctx.callerCapabilities.has("workspace:write"),
          assertActiveForConnectorMutation: (ctx) =>
            ctx
              .assertCallerTurnActive()
              .pipe(Effect.mapError((err) => new Error(`${err.code}: ${err.message}`))),
          ledger: input.codeMode.ledger,
          createdByForContext: (ctx) => `thread:${ctx.callerThreadId}`,
        });
        const sanitizedExecuteInputSchema = sanitizeToolInputSchema(
          tools.executeDefinition.inputSchema,
        ) as Record<string, unknown>;
        return {
          tools,
          servedSearchDefinition: {
            ...tools.searchDefinition,
            inputSchema: sanitizeToolInputSchema(tools.searchDefinition.inputSchema) as Record<
              string,
              unknown
            >,
          },
          servedExecuteDefinitionFor: (
            ctx: Omit<ToolContext, "jsonRpcRequestId">,
            requestId: JsonRpcId,
          ) =>
            tools.describeExecuteDefinition({ ...ctx, jsonRpcRequestId: requestId }).pipe(
              Effect.map((def) => ({
                ...def,
                inputSchema: sanitizedExecuteInputSchema,
              })),
            ),
        };
      })()
    : null;
  const handleRequest = (
    request: JsonRpcRequest,
    context: Omit<ToolContext, "jsonRpcRequestId">,
  ): Effect.Effect<McpJsonRpcResponse> =>
    Effect.gen(function* () {
      switch (request.method) {
        case "initialize":
          return jsonRpcResult(
            request.id,
            buildMcpInitializeResult({
              requestedProtocolVersion: request.params.protocolVersion,
              serverVersion: "1.0.0",
              instructions: input.instructions,
            }),
          );
        case "ping":
          return jsonRpcResult(request.id, {});
        case "tools/list": {
          const permitted = permittedTools(context);
          const hidden = yield* hiddenGroupsFor(context);
          const listed = permitted.filter((tool) => {
            const group = saintToolGroupFor(tool.definition.name);
            return group === null || !hidden.has(group);
          });
          const codeModeTools =
            codeModeRuntime && context.callerCapabilities.has("thread:read")
              ? [
                  codeModeRuntime.servedSearchDefinition,
                  yield* codeModeRuntime.servedExecuteDefinitionFor(context, request.id),
                ]
              : [];
          return jsonRpcResult(request.id, {
            tools: [
              ...listed.map(servedDefinition),
              // Only sessions with hidden tools need the index and dispatcher.
              ...(listed.length < permitted.length
                ? [SAINT_TOOLS_INDEX_DEFINITION, SAINT_TOOL_DISPATCH_DEFINITION]
                : []),
              ...codeModeTools,
            ],
          });
        }
        case "tools/call": {
          const toolName = request.params.name;
          if (typeof toolName !== "string") {
            return jsonRpcError(request.id, JSON_RPC_INVALID_PARAMS, "Missing tool name.");
          }
          if (
            codeModeRuntime &&
            (toolName === SAINT_API_SEARCH_TOOL || toolName === SAINT_API_EXECUTE_TOOL)
          ) {
            if (!context.callerCapabilities.has("thread:read")) {
              if (input.onCapabilityDenied) {
                yield* input.onCapabilityDenied({
                  toolName,
                  requiredCapability: "thread:read",
                  callerThreadId: context.callerThreadId,
                  callerTurnId: context.callerTurnId,
                });
              }
              return jsonRpcResult(
                request.id,
                gatewayToolErrorResult(
                  new GatewayToolError(
                    "capability_denied",
                    "This provider session is not authorized for thread:read.",
                    { requiredCapability: "thread:read" },
                  ),
                ),
              );
            }
            if (input.authorizeToolCall) {
              const verdict = yield* input.authorizeToolCall({
                toolName,
                callerThreadId: context.callerThreadId,
              });
              if (!verdict.allowed) {
                return jsonRpcResult(
                  request.id,
                  gatewayToolErrorResult(
                    new GatewayToolError("capability_denied", verdict.reason, { policy: "aegis" }),
                  ),
                );
              }
            }
            const rawArgs = asRecord(request.params.arguments) ?? {};
            const codeModeHandler =
              toolName === SAINT_API_SEARCH_TOOL
                ? codeModeRuntime.tools.handleSearch
                : codeModeRuntime.tools.handleExecute;
            const cmResult = yield* Effect.suspend(() =>
              codeModeHandler(rawArgs, { ...context, jsonRpcRequestId: request.id }),
            ).pipe(
              Effect.catchDefect((defect) => Effect.succeed(mcpToolResultError(errorText(defect)))),
            );
            if (!cmResult.isError && input.resolveContextPressureHint) {
              const hint = yield* input
                .resolveContextPressureHint({ toolName, context })
                .pipe(Effect.catch(() => Effect.succeed(null)));
              if (hint) {
                return jsonRpcResult(request.id, {
                  ...cmResult,
                  content: [...cmResult.content, { type: "text", text: hint }],
                });
              }
            }
            return jsonRpcResult(request.id, cmResult);
          }
          if (toolName === SAINT_TOOLS_INDEX_TOOL) {
            return jsonRpcResult(
              request.id,
              describeTools(asRecord(request.params.arguments) ?? {}, permittedTools(context)),
            );
          }
          if (toolName === SAINT_TOOL_DISPATCH_TOOL) {
            const dispatch = asRecord(request.params.arguments) ?? {};
            const innerName = dispatch.name;
            if (
              typeof innerName !== "string" ||
              innerName.length === 0 ||
              innerName === SAINT_TOOLS_INDEX_TOOL ||
              innerName === SAINT_TOOL_DISPATCH_TOOL
            ) {
              return jsonRpcResult(
                request.id,
                mcpToolResultError(
                  `${SAINT_TOOL_DISPATCH_TOOL} needs "name": an exact tool name from ${SAINT_TOOLS_INDEX_TOOL}.`,
                ),
              );
            }
            const innerArgs = dispatch.arguments === undefined ? {} : asRecord(dispatch.arguments);
            if (innerArgs === null) {
              return jsonRpcResult(
                request.id,
                mcpToolResultError(`${SAINT_TOOL_DISPATCH_TOOL} "arguments" must be an object.`),
              );
            }
            // Re-enter the ordinary path: every check below applies unchanged.
            return yield* handleRequest(
              { ...request, params: { name: innerName, arguments: innerArgs } },
              context,
            );
          }
          const readCallerAuthorityError = () =>
            context.assertCallerTurnActive().pipe(
              Effect.match({
                onFailure: (error) => error,
                onSuccess: () => null,
              }),
            );
          const capabilityDeniedResult = (requiredCapability: string) =>
            jsonRpcResult(
              request.id,
              gatewayToolErrorResult(
                new GatewayToolError(
                  "capability_denied",
                  `This provider session is not authorized for ${requiredCapability}.`,
                  { requiredCapability },
                ),
              ),
            );
          const tool = toolsByName.get(toolName);
          if (!tool) {
            // Entirely-unknown names stay INVALID_PARAMS — except a computer
            // tool the caller's session was never granted: that is a
            // capability truth, not a typo, so it denies like a known one.
            const computerControlCapability = input.computerControlCapability;
            if (
              computerControlCapability === undefined ||
              context.callerCapabilities.has(computerControlCapability) ||
              input.isComputerToolName?.(toolName) !== true
            ) {
              return jsonRpcError(
                request.id,
                JSON_RPC_INVALID_PARAMS,
                `Unknown tool "${toolName}".`,
              );
            }
            // Computer tools need an active turn: an inactive turn reports the
            // authority error and never fires the denial hook.
            const authorityError = yield* readCallerAuthorityError();
            if (authorityError !== null) {
              return jsonRpcResult(request.id, gatewayToolErrorResult(authorityError));
            }
            if (input.onCapabilityDenied) {
              yield* input.onCapabilityDenied({
                toolName,
                requiredCapability: computerControlCapability,
                callerThreadId: context.callerThreadId,
                callerTurnId: context.callerTurnId,
              });
            }
            return capabilityDeniedResult(computerControlCapability);
          }
          const rawArgs = request.params.arguments;
          const args = asRecord(rawArgs) ?? {};
          const result = yield* executeCatalogTool(tool, toolName, args, context, request.id);
          if (
            !result.isError &&
            toolName !== "saint_fork_continue" &&
            toolName !== "saint_context" &&
            input.resolveContextPressureHint
          ) {
            const hint = yield* input
              .resolveContextPressureHint({ toolName, context })
              .pipe(Effect.catch(() => Effect.succeed(null)));
            if (hint) {
              return jsonRpcResult(request.id, {
                ...result,
                content: [...result.content, { type: "text", text: hint }],
              });
            }
          }
          return jsonRpcResult(request.id, result);
        }
        default:
          return jsonRpcError(
            request.id,
            JSON_RPC_METHOD_NOT_FOUND,
            `Method "${request.method}" is not supported.`,
          );
      }
    });

  return (requestInput) =>
    Effect.gen(function* () {
      const token = extractBearerToken(requestInput.authorizationHeader);
      const callerSession = token ? input.credentials.verifySession(token) : null;
      if (!token || !callerSession) {
        return invalidSessionResponse(
          "revoked-token",
          "caller_session_inactive: Missing, revoked, or invalid provider-session credential. Do not retry with this token; revoke the lease and re-lease a fresh provider session.",
          "reauthenticate",
        );
      }
      const callerThreadId = callerSession.threadId;
      const callerThread = yield* input.snapshotQuery
        .getThreadShellById(ThreadId.makeUnsafe(callerThreadId))
        .pipe(Effect.catch(() => Effect.succeed(Option.none())));
      if (Option.isNone(callerThread)) {
        return invalidSessionResponse(
          "thread-gone",
          "Bearer token refers to a thread that no longer exists. Do not retry; the thread is gone.",
          "do-not-retry",
        );
      }
      const liveProvider = callerThread.value.session?.providerName;
      if ((liveProvider ?? callerThread.value.modelSelection.provider) !== callerSession.provider) {
        return invalidSessionResponse(
          "provider-mismatch",
          "caller_session_inactive: Provider session no longer owns this thread. Do not retry with this token; re-lease thread ownership before calling again.",
          "re-lease",
        );
      }
      // ponytail: unowned (pre-scoping) projects stay unscoped; no client can open them anyway.
      const callerClientScope = input.clientScoped
        ? yield* input.snapshotQuery.getProjectShellById(callerThread.value.projectId).pipe(
            Effect.map((project) =>
              Option.isSome(project) ? (project.value.ownerClientId ?? null) : null,
            ),
            Effect.catch(() => Effect.succeed(null)),
          )
        : null;
      const callerWriteAuthority =
        callerThread.value.latestTurn?.state === "running"
          ? input.credentials.bindWriteAuthority(token, callerThread.value.latestTurn.turnId)
          : null;
      const assertCallerTurnActive = () =>
        Effect.gen(function* () {
          if (callerWriteAuthority === null) {
            return yield* Effect.fail(
              new GatewayToolError(
                "caller_turn_inactive",
                "This Saint write was rejected because this credential had no write authority for the exact active turn when the MCP request arrived.",
                {
                  callerThreadId,
                  latestTurnId: callerThread.value.latestTurn?.turnId ?? null,
                },
              ),
            );
          }
          if (!input.credentials.verifyWriteAuthority(callerWriteAuthority)) {
            return yield* Effect.fail(
              new GatewayToolError(
                "caller_session_inactive",
                "This Saint write was rejected because its provider-session authority is no longer active.",
                { callerThreadId },
              ),
            );
          }
          const caller = yield* input
            .requireThreadShell(callerThreadId)
            .pipe(
              Effect.mapError(
                (error) =>
                  new GatewayToolError(
                    "caller_turn_inactive",
                    "This Saint write was rejected because the caller thread could no longer be verified.",
                    { callerThreadId, error: errorText(error) },
                  ),
              ),
            );
          if (
            caller.latestTurn?.state !== "running" ||
            caller.latestTurn.turnId !== callerWriteAuthority.turnId
          ) {
            return yield* Effect.fail(
              new GatewayToolError(
                "caller_turn_inactive",
                "This Saint write was rejected because the turn that received this MCP request is no longer active. In-flight requests cannot inherit authority from a later turn.",
                {
                  callerThreadId,
                  authorizedTurnId: callerWriteAuthority.turnId,
                  latestTurnId: caller.latestTurn?.turnId ?? null,
                  latestTurnState: caller.latestTurn?.state ?? null,
                },
              ),
            );
          }
        });
      const context: Omit<ToolContext, "jsonRpcRequestId"> = {
        principal: {
          kind: "provider-session",
          sessionKey: callerSession.sessionKey,
          threadId: callerThreadId,
          provider: callerSession.provider,
          turnId: callerWriteAuthority?.turnId ?? null,
        },
        callerThreadId,
        // The nickname first: a subagent that has one is known by it, and its
        // title describes the work rather than who is doing it.
        callerThreadLabel: callerThread.value.subagentNickname ?? callerThread.value.title ?? null,
        callerSessionKey: callerSession.sessionKey,
        callerProvider: callerSession.provider,
        callerCapabilities: callerSession.capabilities,
        callerTurnId: callerWriteAuthority?.turnId ?? null,
        assertCallerTurnActive,
        callerConnectors: input.credentials.listCodeModeConnectors?.(token) ?? [],
      };

      const rawMessages = Array.isArray(requestInput.body)
        ? requestInput.body
        : [requestInput.body];
      if (rawMessages.length === 0) {
        return invalidRequestResponse(400, "Empty JSON-RPC batch.");
      }
      if (rawMessages.length > MCP_MAX_BATCH_MESSAGES) {
        return invalidRequestResponse(
          400,
          `JSON-RPC batches may contain at most ${MCP_MAX_BATCH_MESSAGES} messages.`,
        );
      }
      const parsedMessages = rawMessages.map(parseMcpMessage);
      const requestIds = new Set<string>();
      for (const parsed of parsedMessages) {
        if (parsed.kind !== "request") continue;
        const key = requestIdKey(parsed.request.id);
        if (requestIds.has(key)) {
          return invalidRequestResponse(
            400,
            `Duplicate JSON-RPC request id ${JSON.stringify(parsed.request.id)} in one batch.`,
            parsed.request.id,
          );
        }
        requestIds.add(key);
      }
      const responseSlots: McpResponseSlot[] = [];
      const cancellationRequestIds: Array<string | number> = [];

      // Start every request before awaiting any of them. Apart from avoiding
      // head-of-line blocking for ordinary batches, this guarantees that a
      // cancellation notification in the same batch can see its target even
      // when the notification appears first.
      for (const parsed of parsedMessages) {
        switch (parsed.kind) {
          case "request": {
            const registered = yield* Deferred.make<void>();
            let unregister: () => void = () => undefined;
            let requestStarted = false;
            let cancellationRequested = false;
            const requestEffect = Deferred.await(registered).pipe(
              Effect.andThen(
                handleRequest(parsed.request, context).pipe(
                  Effect.provideService(CurrentClientScope, callerClientScope),
                ),
              ),
              Effect.catch((error) =>
                Effect.succeed(
                  jsonRpcResult(parsed.request.id, mcpToolResultError(errorText(error))),
                ),
              ),
              Effect.ensuring(
                Effect.sync(() => {
                  unregister();
                }),
              ),
            );
            const fiber = yield* requestEffect.pipe(Effect.forkChild({ startImmediately: true }));
            unregister = input.credentials.registerInFlightRequest({
              sessionKey: callerSession.sessionKey,
              turnId: context.callerTurnId,
              requestId: parsed.request.id,
              cancel: () => {
                cancellationRequested = true;
                if (!requestStarted) return Promise.resolve();
                return new Promise<void>((resolve) => {
                  // Avoid interrupting re-entrantly while an async Effect is
                  // still installing its AbortController finalizer. The fiber
                  // observer is the cleanup barrier returned to Stop.
                  queueMicrotask(() => {
                    if (fiber.pollUnsafe() !== undefined) {
                      resolve();
                      return;
                    }
                    fiber.addObserver(() => resolve());
                    fiber.interruptUnsafe();
                  });
                });
              },
            });
            if (cancellationRequested) {
              // A terminal-turn tombstone cancelled this request during
              // registration. The handler is still fenced behind `registered`,
              // so a direct interruption is safe and no browser work can start.
              fiber.interruptUnsafe();
            } else {
              requestStarted = true;
              yield* Deferred.succeed(registered, undefined);
            }
            responseSlots.push({ kind: "request", fiber });
            break;
          }
          case "notification": {
            if (parsed.notification.method === "notifications/cancelled") {
              const cancelledId = parsed.notification.params.requestId;
              if (typeof cancelledId === "string" || typeof cancelledId === "number") {
                cancellationRequestIds.push(cancelledId);
              }
            }
            responseSlots.push({ kind: "none" });
            break;
          }
          case "response":
            responseSlots.push({ kind: "none" });
            break;
          case "invalid":
            responseSlots.push({
              kind: "immediate",
              response: jsonRpcError(
                parsed.id,
                JSON_RPC_INVALID_REQUEST,
                "Invalid JSON-RPC message.",
              ),
            });
            break;
        }
      }

      for (const cancelledId of cancellationRequestIds) {
        input.credentials.cancelInFlightRequests({
          sessionKey: callerSession.sessionKey,
          requestId: cancelledId,
        });
      }

      const resolvedResponses = yield* Effect.forEach(
        responseSlots,
        (slot) => {
          if (slot.kind === "none") return Effect.succeed(null);
          if (slot.kind === "immediate") return Effect.succeed(slot.response);
          return Fiber.await(slot.fiber).pipe(
            Effect.map((exit) =>
              Exit.match(exit, {
                onFailure: (cause) =>
                  Cause.hasInterruptsOnly(cause)
                    ? null
                    : jsonRpcResult(null, mcpToolResultError(Cause.pretty(cause))),
                onSuccess: (response) => response,
              }),
            ),
          );
        },
        { concurrency: "unbounded" },
      );
      const responses = resolvedResponses.filter(
        (response): response is McpJsonRpcResponse => response !== null,
      );
      if (responses.length === 0) return { status: 202 };
      return {
        status: 200,
        body: Array.isArray(requestInput.body) ? responses : responses[0],
      };
    });
}
