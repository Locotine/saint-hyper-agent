// FILE: codeModeBridge.ts
// Purpose: Lazy, cached MCP `tools/list` introspection and `tools/call` bridge
//          over `McpConnectors.forward` (covering both remote OAuth/HTTP MCP
//          connectors and shared local `McpHub` stdio servers) for Saint Code Mode.
// Layer: MCP Connectors / Agent gateway Code Mode

import { randomUUID } from "node:crypto";

import { Effect } from "effect";

import { version as serverVersion } from "../../package.json" with { type: "json" };
import type { ConnectorCatalogServerInput } from "../agentGateway/codeMode/sdkCatalog.ts";
import type { McpToolDefinition } from "../agentGateway/protocol.ts";
import type { AgentGatewayConnectorRegistration } from "../agentGateway/Services/AgentGatewayCredentials.ts";
import { MCP_CONNECTOR_PROTOCOL_VERSION, type McpConnectorProxyResult } from "./proxy.ts";
import type { McpConnectorsShape } from "./Services/McpConnectors.ts";

export const CONNECTOR_SCHEMA_CACHE_TTL_MS = 5 * 60_000;
export const CONNECTOR_PROBE_TIMEOUT_MS = 10_000;
export const CONNECTOR_CALL_TIMEOUT_MS = 120_000;
export const CONNECTOR_MAX_TOOLS_PER_SERVER = 500;
const MAX_LIST_PAGES = 5;

interface CachedConnectorState {
  sessionId: string | null;
  initialized: boolean;
  tools: ReadonlyArray<McpToolDefinition> | null;
  fetchedAt: number;
}

export interface McpConnectorCodeModeBridge {
  readonly loadCatalog: (
    registrations: ReadonlyArray<AgentGatewayConnectorRegistration>,
  ) => Effect.Effect<ReadonlyArray<ConnectorCatalogServerInput>>;
  readonly callTool: (input: {
    readonly connectorId: string;
    readonly serverName: string;
    readonly toolName: string;
    readonly args: Record<string, unknown>;
  }) => Effect.Effect<unknown, Error>;
  readonly invalidate: (connectorId?: string) => void;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function extractJsonRpcPayload(result: McpConnectorProxyResult): Record<string, unknown> {
  if (result.body.kind === "json") {
    const raw = Array.isArray(result.body.value) ? result.body.value[0] : result.body.value;
    if (isRecord(raw)) {
      if (isRecord(raw.error)) {
        const message =
          typeof raw.error.message === "string" ? raw.error.message : JSON.stringify(raw.error);
        throw new Error(message);
      }
      if ("result" in raw && isRecord(raw.result)) {
        return raw.result;
      }
      return raw;
    }
  }
  if (result.body.kind === "text") {
    throw new Error(
      `Connector HTTP ${result.status}: ${result.body.value.slice(0, 240) || "Unexpected text response."}`,
    );
  }
  throw new Error(`Connector HTTP ${result.status}: Empty response.`);
}

function parseToolDefinitions(rawTools: unknown): McpToolDefinition[] {
  if (!Array.isArray(rawTools)) return [];
  const parsed: McpToolDefinition[] = [];
  for (const item of rawTools) {
    if (!isRecord(item) || typeof item.name !== "string" || !item.name.trim()) continue;
    const description =
      typeof item.description === "string" && item.description.trim().length > 0
        ? item.description.trim()
        : `MCP tool ${item.name}`;
    const inputSchema = isRecord(item.inputSchema)
      ? item.inputSchema
      : { type: "object", properties: {} };
    const annotationsRaw = isRecord(item.annotations) ? item.annotations : undefined;
    parsed.push({
      name: item.name,
      description,
      inputSchema,
      ...(annotationsRaw
        ? {
            annotations: {
              ...(typeof annotationsRaw.readOnlyHint === "boolean"
                ? { readOnlyHint: annotationsRaw.readOnlyHint }
                : {}),
              ...(typeof annotationsRaw.destructiveHint === "boolean"
                ? { destructiveHint: annotationsRaw.destructiveHint }
                : {}),
              ...(typeof annotationsRaw.idempotentHint === "boolean"
                ? { idempotentHint: annotationsRaw.idempotentHint }
                : {}),
              ...(typeof annotationsRaw.openWorldHint === "boolean"
                ? { openWorldHint: annotationsRaw.openWorldHint }
                : {}),
            },
          }
        : {}),
    });
  }
  return parsed;
}

export function unwrapMcpCallPayload(payload: Record<string, unknown>): unknown {
  if (payload.isError === true) {
    const content = Array.isArray(payload.content) ? payload.content : [];
    const messages = content
      .filter((part): part is Record<string, unknown> => isRecord(part))
      .map((part) => (typeof part.text === "string" ? part.text : JSON.stringify(part)))
      .filter((line) => line.length > 0);
    throw new Error(messages.join("\n") || "MCP tool returned an error.");
  }

  if ("structuredContent" in payload && payload.structuredContent !== undefined) {
    return payload.structuredContent;
  }

  const content = Array.isArray(payload.content) ? payload.content : [];
  const textParts = content
    .filter((part): part is Record<string, unknown> => isRecord(part) && part.type === "text")
    .map((part) => (typeof part.text === "string" ? part.text : ""));

  if (textParts.length > 0 && textParts[0] !== undefined) {
    const first = textParts[0].trim();
    if (
      (first.startsWith("{") && first.endsWith("}")) ||
      (first.startsWith("[") && first.endsWith("]"))
    ) {
      try {
        return JSON.parse(first);
      } catch {
        // Fall through to plain text wrapper.
      }
    }
    if (textParts.length === 1 && content.length === 1) {
      return first;
    }
    return { text: textParts.join("\n"), content };
  }

  return payload;
}

export function makeMcpConnectorCodeModeBridge(input: {
  readonly connectors: Pick<McpConnectorsShape, "forward">;
  readonly clientVersion?: string | undefined;
  readonly cacheTtlMs?: number | undefined;
  readonly now?: () => number;
}): McpConnectorCodeModeBridge {
  const cacheTtlMs = input.cacheTtlMs ?? CONNECTOR_SCHEMA_CACHE_TTL_MS;
  const now = input.now ?? Date.now;
  const clientVersion = input.clientVersion ?? serverVersion;
  const states = new Map<string, CachedConnectorState>();

  const getOrCreateState = (connectorId: string): CachedConnectorState => {
    let state = states.get(connectorId);
    if (!state) {
      state = {
        sessionId: null,
        initialized: false,
        tools: null,
        fetchedAt: 0,
      };
      states.set(connectorId, state);
    }
    return state;
  };

  const ensureInitialized = (connectorId: string, forceReset = false) =>
    Effect.gen(function* () {
      const state = getOrCreateState(connectorId);
      if (forceReset) {
        state.sessionId = null;
        state.initialized = false;
      }
      if (state.initialized) {
        return state;
      }

      const initResponse = yield* input.connectors.forward(connectorId, {
        method: "POST",
        protocolVersion: MCP_CONNECTOR_PROTOCOL_VERSION,
        body: {
          jsonrpc: "2.0",
          id: `cm-init-${randomUUID()}`,
          method: "initialize",
          params: {
            protocolVersion: MCP_CONNECTOR_PROTOCOL_VERSION,
            capabilities: {},
            clientInfo: { name: "Saint", version: clientVersion },
          },
        },
      });

      yield* Effect.try({
        try: () => extractJsonRpcPayload(initResponse),
        catch: (err) => (err instanceof Error ? err : new Error(String(err))),
      });
      state.sessionId = initResponse.sessionId ?? state.sessionId;
      state.initialized = true;

      yield* input.connectors
        .forward(connectorId, {
          method: "POST",
          sessionId: state.sessionId ?? undefined,
          protocolVersion: MCP_CONNECTOR_PROTOCOL_VERSION,
          body: {
            jsonrpc: "2.0",
            method: "notifications/initialized",
          },
        })
        .pipe(Effect.catch(() => Effect.void));

      return state;
    });

  const sendRpcWithSessionRecovery = (
    connectorId: string,
    method: string,
    params: Record<string, unknown>,
  ) =>
    Effect.gen(function* () {
      let state = yield* ensureInitialized(connectorId, false);
      const makeBody = () => ({
        jsonrpc: "2.0",
        id: `cm-${randomUUID()}`,
        method,
        params,
      });

      let response = yield* input.connectors.forward(connectorId, {
        method: "POST",
        sessionId: state.sessionId ?? undefined,
        protocolVersion: MCP_CONNECTOR_PROTOCOL_VERSION,
        body: makeBody(),
      });

      if (response.status === 404 && state.sessionId !== null) {
        state = yield* ensureInitialized(connectorId, true);
        response = yield* input.connectors.forward(connectorId, {
          method: "POST",
          sessionId: state.sessionId ?? undefined,
          protocolVersion: MCP_CONNECTOR_PROTOCOL_VERSION,
          body: makeBody(),
        });
      }

      if (response.sessionId) {
        state.sessionId = response.sessionId;
      }
      return yield* Effect.try({
        try: () => extractJsonRpcPayload(response),
        catch: (err) => (err instanceof Error ? err : new Error(String(err))),
      });
    });

  const loadToolsForConnector = (registration: AgentGatewayConnectorRegistration) =>
    Effect.gen(function* () {
      const state = getOrCreateState(registration.connectorId);
      const currentNow = now();
      if (state.tools !== null && currentNow - state.fetchedAt < cacheTtlMs) {
        return {
          connectorId: registration.connectorId,
          serverName: registration.name,
          tools: state.tools,
        } satisfies ConnectorCatalogServerInput;
      }

      const collected: McpToolDefinition[] = [];
      let cursor: string | undefined;

      for (let page = 0; page < MAX_LIST_PAGES; page += 1) {
        const result = yield* sendRpcWithSessionRecovery(
          registration.connectorId,
          "tools/list",
          cursor ? { cursor } : {},
        );
        const pageTools = parseToolDefinitions(result.tools);
        for (const tool of pageTools) {
          if (collected.length >= CONNECTOR_MAX_TOOLS_PER_SERVER) break;
          collected.push(tool);
        }
        const nextCursor =
          typeof result.nextCursor === "string" && result.nextCursor.trim().length > 0
            ? result.nextCursor.trim()
            : undefined;
        if (!nextCursor || collected.length >= CONNECTOR_MAX_TOOLS_PER_SERVER) {
          break;
        }
        cursor = nextCursor;
      }

      state.tools = collected;
      state.fetchedAt = now();

      return {
        connectorId: registration.connectorId,
        serverName: registration.name,
        tools: collected,
      } satisfies ConnectorCatalogServerInput;
    });

  return {
    loadCatalog: (registrations) =>
      registrations.length === 0
        ? Effect.succeed([])
        : Effect.all(
            registrations.map((reg) =>
              loadToolsForConnector(reg).pipe(
                Effect.timeoutOption(CONNECTOR_PROBE_TIMEOUT_MS),
                Effect.map((opt) => (opt._tag === "Some" ? opt.value : null)),
                Effect.catch(() => Effect.succeed(null)),
              ),
            ),
            { concurrency: 4 },
          ).pipe(
            Effect.map((items) =>
              items.filter(
                (item): item is ConnectorCatalogServerInput =>
                  item !== null && item.tools.length > 0,
              ),
            ),
          ),

    callTool: ({ connectorId, serverName, toolName, args }) =>
      Effect.gen(function* () {
        const payload = yield* sendRpcWithSessionRecovery(connectorId, "tools/call", {
          name: toolName,
          arguments: args,
        }).pipe(
          Effect.timeoutOption(CONNECTOR_CALL_TIMEOUT_MS),
          Effect.flatMap((opt) =>
            opt._tag === "Some"
              ? Effect.succeed(opt.value)
              : Effect.fail(
                  new Error(
                    `Connector '${serverName}' timed out calling '${toolName}' after ${CONNECTOR_CALL_TIMEOUT_MS}ms.`,
                  ),
                ),
          ),
        );
        return yield* Effect.try({
          try: () => unwrapMcpCallPayload(payload),
          catch: (err) => (err instanceof Error ? err : new Error(String(err))),
        });
      }).pipe(Effect.mapError((err) => (err instanceof Error ? err : new Error(String(err))))),

    invalidate: (connectorId) => {
      if (connectorId !== undefined) {
        states.delete(connectorId);
      } else {
        states.clear();
      }
    },
  };
}
