import type { McpServerStatus } from "@anthropic-ai/claude-agent-sdk";
import type {
  ProviderGetMcpStatusResult,
  ProviderMcpServerState,
  ProviderMcpServerStatus,
} from "@saint/contracts";

const CLAUDE_LIVE_MCP_STATES: ReadonlySet<string> = new Set<ProviderMcpServerState>([
  "connected",
  "needs-auth",
  "failed",
  "pending",
  "disabled",
]);

/**
 * Map the Claude Agent SDK `mcpServerStatus()` response to Saint's
 * provider-neutral MCP status result. Entries without a usable name are
 * dropped because the contract requires a non-empty server name.
 */
export function formatClaudeMcpStatusResult(
  statuses: ReadonlyArray<McpServerStatus>,
): ProviderGetMcpStatusResult {
  const servers: ProviderMcpServerStatus[] = [];
  for (const status of statuses) {
    const name = typeof status.name === "string" ? status.name.trim() : "";
    if (!name) continue;
    const scope = status.scope?.trim();
    const error = status.error?.trim();
    const transport = claudeMcpTransport(status.config);
    servers.push({
      name,
      // A state newer than this mapping is still a server Claude knows about;
      // report it as configured rather than guessing a connection state.
      status: CLAUDE_LIVE_MCP_STATES.has(status.status)
        ? (status.status as ProviderMcpServerState)
        : "configured",
      ...(Array.isArray(status.tools) ? { toolCount: status.tools.length } : {}),
      ...(scope ? { scope } : {}),
      ...(transport ? { transport } : {}),
      ...(error ? { error } : {}),
    });
  }
  return { supported: true, live: true, servers };
}

function claudeMcpTransport(config: McpServerStatus["config"]): string | undefined {
  if (!config) return undefined;
  if (typeof config.type === "string" && config.type.trim()) return config.type.trim();
  // Stdio configs may omit `type`; a command marks the stdio transport.
  if ("command" in config && typeof config.command === "string") return "stdio";
  return undefined;
}
