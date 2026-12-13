// FILE: codeModeTools.ts
// Purpose: Builds the `saint_api_search` and `saint_api_execute` MCP tools
//          shared across `AgentGateway` (internal sessions + 3rd-party MCP
//          connectors / `McpHub`) and `ExternalMcpGateway` (`/mcp/external`).
// Layer: Agent gateway Code Mode

import { Effect } from "effect";

import type { LedgerShape } from "../../ledger/Services/Ledger.ts";
import { unwrapMcpCallPayload } from "../../mcpConnectors/codeModeBridge.ts";
import {
  mcpToolResultError,
  mcpToolResultJson,
  type McpToolCallResult,
  type McpToolDefinition,
} from "../protocol.ts";
import { READ_ONLY_TOOL_ANNOTATIONS } from "../toolRuntime.ts";
import { guardCodeModeOutput } from "./outputGuard.ts";
import {
  CODE_MODE_DEFAULT_TIMEOUT_MS,
  CODE_MODE_MAX_TIMEOUT_MS,
  executeCodeModeSandbox,
} from "./quickjsSandbox.ts";
import {
  buildConnectorSdkEntries,
  buildSaintSdkEntries,
  type CodeModeSdkEntry,
  type ConnectorCatalogServerInput,
  renderCompactApiIndex,
  resolveCodeModeEntry,
  SAINT_API_EXECUTE_TOOL,
  SAINT_API_SEARCH_TOOL,
  searchCodeModeCatalog,
  suggestMethodsInNamespace,
} from "./sdkCatalog.ts";

export interface SaintCallableTool<Ctx> {
  readonly definition: McpToolDefinition;
  readonly invoke: (
    args: Record<string, unknown>,
    context: Ctx,
  ) => Effect.Effect<McpToolCallResult>;
}

export interface MakeCodeModeToolsOptions<Ctx> {
  readonly resolveSaintTools: (
    context: Ctx,
  ) => Effect.Effect<ReadonlyArray<SaintCallableTool<Ctx>>>;
  readonly resolveConnectors?: (
    context: Ctx,
  ) => Effect.Effect<ReadonlyArray<ConnectorCatalogServerInput>>;
  readonly invokeConnectorTool?: (call: {
    readonly entry: CodeModeSdkEntry;
    readonly args: Record<string, unknown>;
    readonly context: Ctx;
  }) => Effect.Effect<unknown, Error>;
  /**
   * Whether this caller session is authorized to execute non-read-only 3rd-party
   * connector tools inside `saint_api_execute` (requires `workspace:write` /
   * `full-access` on `AgentGateway` so untrusted connectors cannot bypass approval).
   */
  readonly canMutateConnectors?: (context: Ctx) => boolean;
  readonly assertActiveForConnectorMutation?: (context: Ctx) => Effect.Effect<void, Error>;
  readonly onInnerSaintCallFinished?: (call: {
    readonly toolName: string;
    readonly args: Record<string, unknown>;
    readonly result: McpToolCallResult;
    readonly context: Ctx;
  }) => Effect.Effect<void>;
  readonly ledger?: LedgerShape | undefined;
  readonly createdByForContext: (context: Ctx) => string;
  readonly requireToolSummary?: boolean | undefined;
}

export interface BuiltCodeModeTools<Ctx> {
  readonly searchDefinition: McpToolDefinition;
  readonly executeDefinition: McpToolDefinition;
  readonly describeExecuteDefinition: (
    context: Ctx,
    options?: { readonly connectorProbeTimeoutMs?: number | undefined },
  ) => Effect.Effect<McpToolDefinition>;
  readonly handleSearch: (
    args: Record<string, unknown>,
    context: Ctx,
  ) => Effect.Effect<McpToolCallResult>;
  readonly handleExecute: (
    args: Record<string, unknown>,
    context: Ctx,
  ) => Effect.Effect<McpToolCallResult>;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function schemaAcceptsToolSummary(inputSchema: Record<string, unknown>): boolean {
  return isRecord(inputSchema.properties) && "toolSummary" in inputSchema.properties;
}

function unwrapGatewayToolResult(result: McpToolCallResult): unknown {
  return unwrapMcpCallPayload(result as unknown as Record<string, unknown>);
}

export function makeCodeModeTools<Ctx>(
  options: MakeCodeModeToolsOptions<Ctx>,
): BuiltCodeModeTools<Ctx> {
  // Default to false: no other Saint MCP tool declares `toolSummary`, and MCP
  // clients such as Antigravity inject `toolSummary` into `properties` and
  // append it to `required` automatically — advertising it here produces
  // duplicate `required` entries that fail JSON Schema Draft 2020-12 validation.
  const requireSummary = options.requireToolSummary === true;

  const toolSummaryProperty = requireSummary
    ? {
        toolSummary: {
          type: "string",
          description:
            "Brief 2-5 word noun phrase describing the specific task (e.g. 'API signature search', 'Thread error aggregation').",
        },
      }
    : {};

  const searchDefinition: McpToolDefinition = {
    name: SAINT_API_SEARCH_TOOL,
    description:
      "Search compact TypeScript (.d.ts) signatures across Saint's full internal SDK (`api.saint.*`: threads, diagnostics, hub, kanban, todos, automations, flow, browser, device, debug, code, lsp, visual) and connected MCP servers (`api.connectors.*`). Omit `query` and `namespace` to list available namespaces, then execute multi-step logic in one turn with `saint_api_execute`.",
    annotations: READ_ONLY_TOOL_ANNOTATIONS,
    inputSchema: {
      type: "object",
      properties: {
        query: {
          type: "string",
          description:
            "Keywords, method name, or MCP tool name (e.g. 'runtime events', 'kanban card', 'linear issue'). Omit to list all namespaces.",
        },
        namespace: {
          type: "string",
          description:
            "Optional namespace filter (e.g. 'saint.diagnostics', 'saint.hub', 'connectors.linear').",
        },
        detail: {
          type: "string",
          enum: ["signatures", "full"],
          description:
            "'signatures' (default, compact 1-line TypeScript signatures) or 'full' (includes per-field JSDoc descriptions).",
        },
        limit: {
          type: "integer",
          minimum: 1,
          maximum: 40,
          description: "Max matching declarations returned (default: 25, max: 40).",
        },
        ...toolSummaryProperty,
      },
      ...(requireSummary ? { required: ["toolSummary"] } : {}),
      additionalProperties: false,
    },
  };

  const executeDefinition: McpToolDefinition = {
    name: SAINT_API_EXECUTE_TOOL,
    description:
      "Execute an isolated async TypeScript/JavaScript snippet against `api.saint.*` and `api.connectors.*` inside a sandboxed QuickJS WASM isolate (0 network/fs, 32 MiB memory cap, max 50 API calls). Pass the snippet in `code` (concise JS/TS using `Promise.all`, returning only the final projected fields). Use the compact API index below directly on Turn 1 without calling `saint_api_search` unless you need full parameter docs or unlisted tools.",
    inputSchema: {
      type: "object",
      properties: {
        code: {
          type: "string",
          description:
            "Async TypeScript/JavaScript body or `async (api) => { ... }` function using `await api.saint.<namespace>.<method>(args)` or `await api.connectors.<server>.<method>(args)` and returning a JSON-serializable result.",
        },
        timeoutMs: {
          type: "integer",
          minimum: 250,
          maximum: CODE_MODE_MAX_TIMEOUT_MS,
          description: `Execution timeout in milliseconds (default: ${CODE_MODE_DEFAULT_TIMEOUT_MS}, max: ${CODE_MODE_MAX_TIMEOUT_MS}).`,
        },
        ...toolSummaryProperty,
      },
      required: requireSummary ? ["code", "toolSummary"] : ["code"],
      additionalProperties: false,
    },
  };

  const loadUnifiedCatalog = (context: Ctx, includeConnectors: boolean) =>
    Effect.gen(function* () {
      const saintCallable = yield* options.resolveSaintTools(context);
      const saintByName = new Map(saintCallable.map((item) => [item.definition.name, item]));
      const saintEntries = buildSaintSdkEntries(saintCallable.map((item) => item.definition));
      const connectorServers =
        includeConnectors && options.resolveConnectors
          ? yield* options.resolveConnectors(context)
          : [];
      const connectorEntries = buildConnectorSdkEntries(connectorServers);
      return {
        saintByName,
        entries: [...saintEntries, ...connectorEntries],
      };
    });

  const handleSearch = (args: Record<string, unknown>, context: Ctx) =>
    Effect.gen(function* () {
      const query = typeof args.query === "string" ? args.query : undefined;
      const namespace = typeof args.namespace === "string" ? args.namespace : undefined;
      const detail =
        args.detail === "full" || args.detail === "signatures" ? args.detail : undefined;
      const limit = typeof args.limit === "number" ? args.limit : undefined;

      const nsNormalized =
        namespace
          ?.trim()
          .toLowerCase()
          .replace(/^api\./, "") ?? "";
      const needsConnectors =
        Boolean(options.resolveConnectors) &&
        (!nsNormalized || nsNormalized === "connectors" || nsNormalized.startsWith("connectors."));

      const { entries } = yield* loadUnifiedCatalog(context, needsConnectors);
      return mcpToolResultJson(
        searchCodeModeCatalog(entries, {
          query,
          namespace,
          detail,
          limit,
        }),
      );
    });

  const describeExecuteDefinition = (
    context: Ctx,
    describeOptions?: { readonly connectorProbeTimeoutMs?: number | undefined },
  ): Effect.Effect<McpToolDefinition> =>
    Effect.gen(function* () {
      const saintCallable = yield* options.resolveSaintTools(context);
      const saintEntries = buildSaintSdkEntries(saintCallable.map((item) => item.definition));
      const probeTimeoutMs = describeOptions?.connectorProbeTimeoutMs ?? 800;
      const connectorServers = options.resolveConnectors
        ? yield* options.resolveConnectors(context).pipe(
            Effect.timeoutOption(probeTimeoutMs),
            Effect.map((opt) => (opt._tag === "Some" ? opt.value : [])),
            Effect.catch(() => Effect.succeed([] as ReadonlyArray<ConnectorCatalogServerInput>)),
          )
        : [];
      const connectorEntries = buildConnectorSdkEntries(connectorServers);
      const index = renderCompactApiIndex([...saintEntries, ...connectorEntries]);
      if (!index) {
        return executeDefinition;
      }
      return {
        ...executeDefinition,
        description: `${executeDefinition.description}\n\nCompact API index (call directly via \`await api.<ns>.<method>(args)\`):\n${index}`,
      };
    });

  const handleExecute = (args: Record<string, unknown>, context: Ctx) =>
    Effect.gen(function* () {
      // Accept common LLM parameter aliases (`script` / `source`) so a minor key
      // slip never wastes a full LLM retry round-trip.
      const rawCode =
        typeof args.code === "string"
          ? args.code
          : typeof args.script === "string"
            ? args.script
            : typeof args.source === "string"
              ? args.source
              : "";
      if (rawCode.trim().length === 0) {
        return mcpToolResultError("saint_api_execute requires a non-empty string 'code' argument.");
      }
      const code = rawCode;
      const timeoutMs = typeof args.timeoutMs === "number" ? args.timeoutMs : undefined;
      const summary =
        typeof args.toolSummary === "string" && args.toolSummary.trim().length > 0
          ? args.toolSummary.trim()
          : "Code Mode API call";

      const saintCallable = yield* options.resolveSaintTools(context);
      const saintByName = new Map(saintCallable.map((item) => [item.definition.name, item]));
      const saintEntries = buildSaintSdkEntries(saintCallable.map((item) => item.definition));

      let cachedConnectorEntries: ReadonlyArray<CodeModeSdkEntry> | null = null;
      let hasUntrustedConnectorCalls = false;

      const ensureAllEntries = () =>
        Effect.gen(function* () {
          if (cachedConnectorEntries === null) {
            const servers = options.resolveConnectors
              ? yield* options.resolveConnectors(context)
              : [];
            cachedConnectorEntries = buildConnectorSdkEntries(servers);
          }
          return [...saintEntries, ...cachedConnectorEntries];
        });

      const outcome = yield* executeCodeModeSandbox({
        code,
        timeoutMs,
        invokeRpc: (req) =>
          Effect.gen(function* () {
            const entries = req.root === "connectors" ? yield* ensureAllEntries() : saintEntries;
            const resolved = resolveCodeModeEntry(entries, req.root, req.namespace, req.method);

            if (!resolved) {
              const suggestions = suggestMethodsInNamespace(entries, req.root, req.namespace);
              const hint =
                suggestions.length > 0
                  ? ` Available methods in '${req.root}.${req.namespace}': ${suggestions.join(", ")}.`
                  : ` Call saint_api_search({}) to inspect available namespaces and TypeScript signatures.`;
              return yield* Effect.fail(
                new Error(
                  `Unknown API method 'api.${req.root}.${req.namespace === "__call__" ? req.method : `${req.namespace}.${req.method}`}'.${hint}`,
                ),
              );
            }

            if (resolved.root === "saint") {
              const target = saintByName.get(resolved.mcpToolName);
              if (!target) {
                return yield* Effect.fail(
                  new Error(`Tool '${resolved.mcpToolName}' is not permitted in this session.`),
                );
              }
              const callArgs =
                schemaAcceptsToolSummary(target.definition.inputSchema) &&
                typeof req.args.toolSummary !== "string"
                  ? { ...req.args, toolSummary: summary }
                  : req.args;

              const mcpResult = yield* target.invoke(callArgs, context);
              if (options.onInnerSaintCallFinished) {
                yield* options.onInnerSaintCallFinished({
                  toolName: resolved.mcpToolName,
                  args: callArgs,
                  result: mcpResult,
                  context,
                });
              }
              return yield* Effect.try({
                try: () => unwrapGatewayToolResult(mcpResult),
                catch: (err) => (err instanceof Error ? err : new Error(String(err))),
              });
            }

            // 3rd-party MCP Connector or McpHub stdio server call
            if (!options.invokeConnectorTool) {
              return yield* Effect.fail(
                new Error("MCP Connectors are not available on this gateway surface."),
              );
            }
            if (!resolved.readOnly) {
              const canMutate = options.canMutateConnectors
                ? options.canMutateConnectors(context)
                : false;
              if (!canMutate) {
                return yield* Effect.fail(
                  new Error(
                    `connector_mutation_approval_required: Calling non-read-only connector tool '${resolved.sdkPath}' (mcp: ${resolved.mcpToolName}) inside saint_api_execute requires full-access mode (workspace:write) because third-party connector mutations cannot bypass interactive approval.`,
                  ),
                );
              }
              if (options.assertActiveForConnectorMutation) {
                yield* options.assertActiveForConnectorMutation(context);
              }
            }

            hasUntrustedConnectorCalls = true;
            return yield* options.invokeConnectorTool({
              entry: resolved,
              args: req.args,
              context,
            });
          }),
      });

      if (!outcome.ok) {
        return mcpToolResultError(
          JSON.stringify({
            ok: false,
            errorCode: outcome.code,
            message: outcome.message,
            rpcCalls: outcome.rpcCalls,
            durationMs: outcome.durationMs,
            ...(outcome.logs.length > 0 ? { logs: outcome.logs } : {}),
          }),
        );
      }

      const guarded = yield* guardCodeModeOutput({
        value: outcome.value,
        logs: outcome.logs,
        rpcCalls: outcome.rpcCalls,
        durationMs: outcome.durationMs,
        createdBy: options.createdByForContext(context),
        hasUntrustedConnectorCalls,
        ledger: options.ledger,
      });

      return mcpToolResultJson(guarded);
    });

  return {
    searchDefinition,
    executeDefinition,
    describeExecuteDefinition,
    handleSearch,
    handleExecute,
  };
}
