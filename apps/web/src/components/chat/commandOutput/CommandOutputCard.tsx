// FILE: CommandOutputCard.tsx
// Purpose: Entry points the transcript uses for slash-command results:
//          - CommandOutputCard renders a provider's own reply (Claude's /usage, /cost,
//            /context, /mcp, /model, /config, "isn't available" notices; Antigravity's
//            print-mode quota and config tables) as the matching card.
//          - AppSlashCommandResultCard renders a result Saint produced itself and stored as
//            a thread activity (Antigravity commands Saint never sends to the model).
// Layer: Chat transcript component

import type { AppSlashCommandResult } from "~/lib/appSlashCommandResult";
import { quotaTableToRateRows, type CommandOutput } from "~/lib/commandOutput";
import { deriveProviderUsageDisplayRow } from "~/lib/providerUsageDisplay";

import { ContextCardView } from "./ContextCard";
import { LiveMcpCard, McpCardView } from "./McpCard";
import {
  ConfigCardView,
  HelpCardView,
  ModelCardView,
  UnavailableCommandHint,
} from "./ModelConfigCards";
import { LiveUsageCard, UsageCardView } from "./UsageCard";

/** Option among Claude's `/model` aliases that names the current model ("Opus 5.5" → opus). */
function currentModelOption(current: string, options: ReadonlyArray<string>): string | null {
  const family = current.toLowerCase().split(/\s+/)[0] ?? "";
  return options.find((option) => option.toLowerCase() === family) ?? null;
}

export function CommandOutputCard({ output, rawText }: { output: CommandOutput; rawText: string }) {
  switch (output.kind) {
    case "usage":
      return <LiveUsageCard report={output.report} rawText={rawText} />;
    case "quotaTable":
      return (
        <LiveUsageCard
          report={null}
          rawText={rawText}
          provider="antigravity"
          fallbackRows={quotaTableToRateRows(output.rows)}
        />
      );
    case "context":
      return (
        <ContextCardView
          model={output.report.model}
          usedTokens={output.report.usedTokens}
          maxTokens={output.report.maxTokens}
          usedPercent={output.report.usedPercent}
          report={output.report}
          rawText={rawText}
        />
      );
    case "mcpSummary":
      return <LiveMcpCard summary={output.summary} rawText={rawText} />;
    case "model":
      return (
        <ModelCardView
          model={output.report.current}
          qualifier={output.report.isDefault ? "default" : null}
          options={output.report.available}
          current={currentModelOption(output.report.current, output.report.available)}
          rawText={rawText}
        />
      );
    case "config":
      return (
        <ConfigCardView
          rows={output.report.rows}
          caption={output.report.kind === "options" ? "Allowed values per setting" : null}
          rawText={rawText}
        />
      );
    case "unavailable":
      return <UnavailableCommandHint command={output.command} />;
  }
}

const NO_CONTEXT_BREAKDOWN = "Antigravity reports total tokens only, not a breakdown by category.";

export function AppSlashCommandResultCard({ result }: { result: AppSlashCommandResult }) {
  const command = result.command;
  switch (command) {
    case "usage":
    case "quota":
    case "credits": {
      const usage = result.usage;
      return (
        <UsageCardView
          provider={result.provider}
          report={null}
          liveRows={(usage?.rows ?? []).map(deriveProviderUsageDisplayRow)}
          context={
            result.context
              ? {
                  usedTokens: result.context.usedTokens,
                  maxTokens: result.context.maxTokens,
                  usedPercent: result.context.usedPercent,
                }
              : null
          }
          planName={usage?.planName ?? null}
          usageLines={usage?.usageLines ?? []}
          notice={usage?.notice ?? null}
          saintContributions={usage?.contributions ?? null}
          handledCommand={command}
        />
      );
    }
    case "context":
      return (
        <ContextCardView
          model={result.context?.model ?? result.model?.model ?? null}
          usedTokens={result.context?.usedTokens ?? null}
          maxTokens={result.context?.maxTokens ?? null}
          usedPercent={result.context?.usedPercent ?? null}
          note={NO_CONTEXT_BREAKDOWN}
          handledCommand={command}
        />
      );
    case "mcp":
      return (
        <McpCardView
          servers={result.mcp?.servers ?? []}
          subtitle="Antigravity session"
          emptyMessage="Saint passed no MCP servers into this Antigravity session."
          handledCommand={command}
        />
      );
    case "model":
      return (
        <ModelCardView
          model={result.model?.model ?? null}
          qualifier={result.model?.effort ? `effort ${result.model.effort}` : null}
          handledCommand={command}
        />
      );
    case "config":
      return (
        <ConfigCardView
          rows={result.config?.rows ?? []}
          caption="Saint settings for this thread"
          handledCommand={command}
        />
      );
    case "help":
      return <HelpCardView commands={result.help?.commands ?? []} handledCommand={command} />;
  }
}
