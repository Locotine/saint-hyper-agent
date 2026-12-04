// FILE: McpCard.tsx
// Purpose: The MCP card for `/mcp`. Claude only prints a one-line summary, so the card lists
//          the live session's servers from Saint's `provider.getMcpStatus` (Claude SDK
//          `mcpServerStatus()`); Antigravity's card lists the servers Saint passed into the
//          session, captured when the command ran.
// Layer: Chat transcript component

import type { ProviderGetMcpStatusResult } from "@saint/contracts";
import { useQuery } from "@tanstack/react-query";
import { useContext, useState } from "react";

import { useHostId } from "~/hosts/hostScope";
import type { AppMcpServer } from "~/lib/appSlashCommandResult";
import type { McpSummary } from "~/lib/commandOutput";
import { projectApiFor, withHostKey } from "~/lib/projectReactQuery";

import { SettingsSegmentedControl } from "../../settings/SettingsSegmentedControl";
import { StatusDot } from "../../ui/status-chip";
import { mcpServersOf } from "../appSlashCommands.logic";
import { CommandOutputContext } from "./commandOutputContext";
import {
  CardSection,
  CollapsibleRows,
  CommandCard,
  HandledInAppNote,
  RawTextDisclosure,
  numberFormat,
} from "./primitives";

type McpFilter = "all" | "connected" | "needs-auth" | "failed";

const STATUS_PRESENTATION: Record<string, { dot: string; label: string }> = {
  connected: { dot: "bg-emerald-500", label: "connected" },
  "needs-auth": { dot: "bg-amber-500", label: "needs sign-in" },
  failed: { dot: "bg-red-500", label: "failed" },
  pending: { dot: "bg-muted-foreground", label: "connecting" },
  disabled: { dot: "bg-muted-foreground/50", label: "disabled" },
  configured: { dot: "bg-info", label: "passed to session" },
};

function statusPresentation(status: string) {
  return STATUS_PRESENTATION[status] ?? { dot: "bg-muted-foreground", label: status };
}

function serverValue(server: AppMcpServer): string {
  if (server.status === "connected" && server.toolCount !== undefined) {
    return `${numberFormat.format(server.toolCount)} ${server.toolCount === 1 ? "tool" : "tools"}`;
  }
  return statusPresentation(server.status).label;
}

export function McpServerList({ servers }: { servers: ReadonlyArray<AppMcpServer> }) {
  const [filter, setFilter] = useState<McpFilter>("all");
  const count = (status: McpFilter) =>
    status === "all" ? servers.length : servers.filter((server) => server.status === status).length;
  const filters = (["all", "connected", "needs-auth", "failed"] as const).filter(
    (status) => status === "all" || count(status) > 0,
  );
  const labels: Record<McpFilter, string> = {
    all: "All",
    connected: "Connected",
    "needs-auth": "Needs sign-in",
    failed: "Failed",
  };
  const visible = filter === "all" ? servers : servers.filter((server) => server.status === filter);
  return (
    <>
      {filters.length > 2 ? (
        <SettingsSegmentedControl
          value={filter}
          onValueChange={setFilter}
          ariaLabel="MCP server status"
          options={filters.map((status) => ({
            value: status,
            label: `${labels[status]} ${count(status)}`,
          }))}
        />
      ) : null}
      <CollapsibleRows
        rows={visible}
        visibleCount={8}
        className="divide-y divide-[color:var(--color-border)]"
        renderRow={(server) => (
          <div
            key={server.name}
            className="flex items-center justify-between gap-3 py-1.5 text-ui-sm"
            title={server.error}
          >
            <span className="flex min-w-0 items-center gap-2">
              <StatusDot aria-hidden className={statusPresentation(server.status).dot} />
              <span className="truncate text-foreground">{server.name}</span>
              {server.scope || server.transport ? (
                <span className="truncate text-muted-foreground">
                  {[server.scope, server.transport].filter(Boolean).join(" · ")}
                </span>
              ) : null}
            </span>
            <span className="shrink-0 tabular-nums text-muted-foreground">
              {serverValue(server)}
            </span>
          </div>
        )}
      />
    </>
  );
}

function summarySubtitle(servers: ReadonlyArray<AppMcpServer>): string {
  const connected = servers.filter((server) => server.status === "connected").length;
  return `${servers.length} ${servers.length === 1 ? "server" : "servers"} · ${connected} connected`;
}

export function McpCardView({
  servers,
  subtitle,
  emptyMessage,
  handledCommand,
  rawText,
}: {
  servers: ReadonlyArray<AppMcpServer>;
  subtitle?: string | null;
  emptyMessage: string;
  handledCommand?: string | null;
  rawText?: string | null;
}) {
  return (
    <div className="my-1 space-y-2">
      <CommandCard
        ariaLabel="MCP servers"
        title="MCP servers"
        subtitle={subtitle ?? (servers.length > 0 ? summarySubtitle(servers) : null)}
      >
        <CardSection>
          {servers.length > 0 ? (
            <McpServerList servers={servers} />
          ) : (
            <p className="text-ui-sm text-muted-foreground">{emptyMessage}</p>
          )}
        </CardSection>
      </CommandCard>
      {handledCommand ? <HandledInAppNote command={handledCommand} quota={false} /> : null}
      {rawText ? <RawTextDisclosure text={rawText} /> : null}
    </div>
  );
}

const EMPTY_MCP_STATUS: ProviderGetMcpStatusResult = { supported: false, live: false, servers: [] };

/** Claude's `/mcp` summary, listed from the live session's MCP status. */
export function LiveMcpCard({ summary, rawText }: { summary: McpSummary; rawText: string }) {
  const thread = useContext(CommandOutputContext);
  const hostId = useHostId();
  const threadId = thread?.threadId ?? null;
  const enabled =
    threadId !== null && thread?.isServerThread === true && thread.provider === "claudeAgent";
  const query = useQuery({
    queryKey: withHostKey(["provider", "mcpStatus", threadId ?? ""] as const, hostId),
    queryFn: async () =>
      threadId ? projectApiFor(hostId).provider.getMcpStatus({ threadId }) : EMPTY_MCP_STATUS,
    enabled,
    staleTime: 15_000,
    retry: false,
  });
  const servers = mcpServersOf(query.data);
  const summaryText = summary.counts.map((part) => `${part.count} ${part.label}`).join(" · ");
  return (
    <McpCardView
      servers={servers}
      subtitle={servers.length > 0 ? null : `${summary.total} servers · ${summaryText}`}
      emptyMessage={
        query.isFetching
          ? "Loading this session's MCP servers…"
          : enabled
            ? "The live session did not report its MCP servers. Start a turn, then run /mcp again."
            : summaryText
      }
      rawText={rawText}
    />
  );
}
