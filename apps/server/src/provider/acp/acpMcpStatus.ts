// FILE: acpMcpStatus.ts
// Purpose: Describe the MCP servers Saint passed into an ACP session as provider MCP status.
// Layer: Provider ACP helper

import type * as Acp from "@agentclientprotocol/sdk";
import type { ProviderMcpServerStatus } from "@saint/contracts";

/**
 * ACP has no MCP status request, so an ACP agent's live connection state is
 * unknown to Saint. This reports only the servers Saint put in `session/new`
 * (or a later `session/load` / `session/resume`) with status `configured`.
 * Only the name and transport are kept; URLs, headers, and env (which carry
 * the Agent Gateway bearer) are never copied.
 */
export function acpConfiguredMcpServerStatuses(
  servers: ReadonlyArray<Acp.McpServer>,
  scope: string,
): Array<ProviderMcpServerStatus> {
  const statuses: Array<ProviderMcpServerStatus> = [];
  for (const server of servers) {
    const name = server.name.trim();
    if (!name) continue;
    statuses.push({
      name,
      status: "configured",
      scope,
      transport: "type" in server && typeof server.type === "string" ? server.type : "stdio",
    });
  }
  return statuses;
}
