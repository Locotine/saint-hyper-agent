// FILE: ContextMonitor.tsx
// Purpose: Reusable Context Monitor UI for every thread and nested session — renders
//          percentage & token ratio, multi-segment category bar, Auto-compact threshold
//          selector, category breakdown rows with dotted-underline drilldown, buffer/free/
//          deferred rows, and collapsible detail drawers (MCP tools, Custom agents, Skills,
//          Memory files, System prompt/tools, and Nested sessions).
// Layer: Chat UI component

import type { ProviderGetContextUsageResult, ProviderKind, ThreadId } from "@saint/contracts";
import { useEffect, useState, type ReactNode } from "react";

import { Button } from "~/components/ui/button";
import { Collapsible, CollapsiblePanel, CollapsibleTrigger } from "~/components/ui/collapsible";
import { DisclosureChevron } from "~/components/ui/DisclosureChevron";
import { DisclosureRegion } from "~/components/ui/DisclosureRegion";
import {
  Menu,
  MenuPopupBase,
  MenuRadioGroup,
  MenuRadioItem,
  MenuTrigger,
} from "~/components/ui/menu";
import { useNowMs } from "~/hooks/useNowMs";
import {
  formatContextWindowTokens,
  formatCostUsd,
  type ContextWindowSnapshot,
} from "~/lib/contextWindow";
import { ChevronDownIcon, RefreshCwIcon } from "~/lib/icons";
import { subagentStatusTextToneClassName } from "~/lib/subagentPresentation";
import { cn } from "~/lib/utils";
import { retainThreadDetailSubscription } from "~/threadDetailSubscriptionRetention";

import { ClaudeCacheDetails } from "./ClaudeCacheDetails";
import {
  deriveContextMonitorViewModel,
  formatContextMonitorTokens,
  type ContextMonitorDrilldownKey,
  type ContextMonitorRow,
  type NestedSessionContextSummary,
} from "./ContextMonitor.logic";

export interface ContextMonitorAutoCompactControl {
  readonly value: string;
  readonly activeLabel: string;
  readonly pendingLabel?: string | null;
  readonly options: ReadonlyArray<{ readonly value: string; readonly label: string }>;
  readonly onChange: (value: string) => void;
}

export interface ContextMonitorCompactAction {
  readonly disabledReason: string | null;
  readonly isSubmitting: boolean;
  readonly onCompact: () => Promise<boolean>;
}

export interface ContextMonitorProps {
  readonly usage: ContextWindowSnapshot | null;
  readonly provider?: ProviderKind | null;
  readonly liveInspection?: ProviderGetContextUsageResult | null;
  readonly isLoadingLiveInspection?: boolean;
  readonly onRefreshLiveInspection?: () => void;
  readonly collapsible?: boolean;
  readonly defaultOpen?: boolean;
  readonly autoCompactControl?: ContextMonitorAutoCompactControl | null;
  readonly activeWindowLabel?: string | null;
  readonly pendingWindowLabel?: string | null;
  readonly cumulativeCostUsd?: number | null;
  readonly showClaudeCache?: boolean;
  readonly compactAction?: ContextMonitorCompactAction;
  readonly nestedSessions?: ReadonlyArray<NestedSessionContextSummary>;
  readonly onOpenNestedSession?: (threadId: ThreadId) => void;
  readonly className?: string;
}

function CategoryRow({
  row,
  active,
  onClick,
}: {
  readonly row: ContextMonitorRow;
  readonly active?: boolean;
  readonly onClick?: () => void;
}) {
  const isClickable = Boolean(onClick);
  const labelContent = (
    <span
      className={cn(
        "min-w-0 truncate text-ui-sm text-muted-foreground",
        row.drilldownKey &&
          "underline decoration-dotted decoration-muted-foreground/45 underline-offset-4",
        active && "text-foreground",
      )}
    >
      {row.name}
    </span>
  );

  const rowInner = (
    <>
      <span
        className="size-2.5 shrink-0 rounded-[3px]"
        style={{ backgroundColor: row.color }}
        aria-hidden="true"
      />
      <span className="min-w-0 flex-1 truncate">{labelContent}</span>
      <span className="shrink-0 text-right text-ui-sm tabular-nums text-muted-foreground">
        {row.tokenLabel}
      </span>
      <span className="w-11 shrink-0 text-right text-ui-sm tabular-nums text-muted-foreground/80">
        {row.percentLabel}
      </span>
    </>
  );

  if (isClickable) {
    return (
      <button
        type="button"
        onClick={onClick}
        className={cn(
          "flex w-full items-center gap-2 rounded-md px-1 py-0.5 text-left transition-colors hover:bg-muted/40",
          active && "bg-muted/35",
        )}
      >
        {rowInner}
      </button>
    );
  }

  return <div className="flex w-full items-center gap-2 px-1 py-0.5">{rowInner}</div>;
}

function DetailDrawer({
  label,
  countLabel,
  open,
  onToggle,
  children,
}: {
  readonly label: string;
  readonly countLabel: string | number;
  readonly open: boolean;
  readonly onToggle: () => void;
  readonly children: ReactNode;
}) {
  return (
    <div className="flex flex-col">
      <button
        type="button"
        onClick={onToggle}
        aria-expanded={open}
        className="flex w-full items-center gap-1.5 rounded-md px-1 py-1 text-left transition-colors hover:bg-muted/40"
      >
        <DisclosureChevron open={open} className="size-3 shrink-0 text-muted-foreground/75" />
        <span className="min-w-0 flex-1 truncate text-ui-sm text-muted-foreground">{label}</span>
        <span className="shrink-0 text-ui-sm tabular-nums text-muted-foreground/80">
          {countLabel}
        </span>
      </button>
      <DisclosureRegion open={open}>
        <div className="mt-0.5 mb-1.5 ml-3 border-l border-border/60 pl-2">{children}</div>
      </DisclosureRegion>
    </div>
  );
}

function NestedSessionRow({
  session,
  onOpen,
}: {
  readonly session: NestedSessionContextSummary;
  readonly onOpen?: (threadId: ThreadId) => void;
}) {
  const usedTokens = session.usage?.usedTokens ?? session.totalTokensFallback ?? 0;
  const maxTokens = session.usage?.maxTokens ?? null;
  const usedPercent =
    session.usage?.usedPercentage ??
    (maxTokens !== null && maxTokens > 0
      ? Math.max(0, Math.min(100, (usedTokens / maxTokens) * 100))
      : null);
  const ratioText =
    maxTokens !== null && maxTokens > 0
      ? `${formatContextMonitorTokens(usedTokens)} / ${formatContextMonitorTokens(maxTokens)}`
      : usedTokens > 0
        ? formatContextMonitorTokens(usedTokens)
        : "No usage yet";

  return (
    <button
      type="button"
      onClick={() => onOpen?.(session.threadId)}
      disabled={!onOpen}
      className="flex w-full flex-col gap-1 rounded-md px-1.5 py-1 text-left transition-colors hover:bg-muted/40 disabled:cursor-default"
    >
      <div className="flex items-center justify-between gap-2">
        <span className="min-w-0 truncate text-ui-xs font-medium text-foreground/90">
          {session.label}
        </span>
        <span className="shrink-0 text-ui-xs tabular-nums text-muted-foreground">
          {usedPercent !== null ? `${Math.round(usedPercent)}%` : "—"}
        </span>
      </div>
      <div className="flex items-center justify-between gap-2 text-ui-xs text-muted-foreground/80">
        <span
          className={cn(
            "min-w-0 truncate",
            session.statusKind && subagentStatusTextToneClassName(session.statusKind),
          )}
        >
          {[session.role, session.modelLabel].filter(Boolean).join(" · ") || "Nested session"}
        </span>
        <span className="shrink-0 tabular-nums">{ratioText}</span>
      </div>
      {usedPercent !== null ? (
        <div className="h-1 w-full overflow-hidden rounded-full bg-muted/40">
          <div
            className="h-full rounded-full bg-blue-500 transition-[width] duration-300"
            style={{ width: `${Math.max(usedPercent > 0 ? 3 : 0, Math.min(100, usedPercent))}%` }}
          />
        </div>
      ) : null}
    </button>
  );
}

export function ContextMonitor(props: ContextMonitorProps) {
  const collapsible = props.collapsible ?? false;
  const [sectionOpen, setSectionOpen] = useState(props.defaultOpen ?? true);
  const [openDrawer, setOpenDrawer] = useState<string | null>(null);
  const nowMs = useNowMs(props.usage?.claudeCache != null, 10_000);

  const nestedSessions = props.nestedSessions ?? [];
  // Keep child thread details subscribed while the Nested sessions drawer is expanded.
  const nestedThreadIdsKey =
    openDrawer === "nestedSessions"
      ? nestedSessions
          .map((session) => session.threadId)
          .toSorted()
          .join("\n")
      : "";
  useEffect(() => {
    if (!nestedThreadIdsKey) return;
    const releases = nestedThreadIdsKey
      .split("\n")
      .map((id) => retainThreadDetailSubscription(id as ThreadId));
    return () => {
      for (const release of releases) release();
    };
  }, [nestedThreadIdsKey]);

  const vm = deriveContextMonitorViewModel({
    usage: props.usage,
    ...(props.liveInspection !== undefined ? { liveInspection: props.liveInspection } : {}),
    ...(props.provider !== undefined ? { provider: props.provider } : {}),
  });

  const toggleDrawer = (key: string) => {
    setOpenDrawer((current) => (current === key ? null : key));
  };

  const handleRowDrilldown = (drilldownKey: ContextMonitorDrilldownKey | undefined) => {
    if (!drilldownKey) return;
    if (
      drilldownKey === "mcpTools" ||
      drilldownKey === "agents" ||
      drilldownKey === "skills" ||
      drilldownKey === "memoryFiles" ||
      drilldownKey === "systemTools" ||
      drilldownKey === "systemPrompt" ||
      drilldownKey === "messages"
    ) {
      toggleDrawer(drilldownKey);
    }
  };

  const showMcpDrawer = vm.mcpToolCount > 0 || vm.mcpTools.length > 0;
  const showAgentsDrawer = vm.customAgentCount > 0 || vm.agents.length > 0;
  const showSkillsDrawer = vm.skillCount > 0 || (vm.skills?.skillFrontmatter.length ?? 0) > 0;
  const showMemoryDrawer = vm.memoryFileCount > 0 || vm.memoryFiles.length > 0;
  const showSystemToolsDrawer = vm.systemTools.length > 0 || vm.deferredBuiltinTools.length > 0;
  const showSystemPromptDrawer = vm.systemPromptSections.length > 0;
  const showMessagesDrawer = vm.messageBreakdown !== null;
  const showNestedDrawer = nestedSessions.length > 0;

  const body = (
    <div className="flex flex-col gap-2.5" data-testid="context-monitor">
      {vm.hasUsage ? (
        <>
          <div className="flex items-baseline justify-between gap-2 px-1">
            <span className="text-ui font-medium text-foreground">
              {vm.usedPercentLabel ?? `${vm.ratioLabel} used`}
            </span>
            <span className="text-ui tabular-nums text-muted-foreground">{vm.ratioLabel}</span>
          </div>

          <div
            className="mx-1 flex h-1.5 overflow-hidden rounded-full bg-muted/45"
            role="progressbar"
            aria-valuenow={vm.usedPercent !== null ? Math.round(vm.usedPercent) : undefined}
            aria-valuemin={0}
            aria-valuemax={100}
            aria-label={
              vm.usedPercentLabel ? `Context ${vm.usedPercentLabel}` : "Context window usage"
            }
          >
            {vm.barSegments.map((segment) => (
              <div
                key={segment.id}
                title={`${segment.name}`}
                className="h-full transition-[width] duration-300 first:rounded-l-full last:rounded-r-full"
                style={{
                  width: `${segment.widthPercent}%`,
                  backgroundColor: segment.color,
                }}
              />
            ))}
          </div>
        </>
      ) : (
        <div className="px-1 text-ui-sm text-muted-foreground">
          No context usage reported for this session yet.
        </div>
      )}

      {props.autoCompactControl && props.autoCompactControl.options.length > 1 ? (
        <div className="flex flex-col gap-1 px-1">
          <div className="flex items-center justify-between gap-2">
            <span className="text-ui-sm font-medium text-foreground">Auto-compact at</span>
            <Menu>
              <MenuTrigger
                render={
                  <button
                    type="button"
                    className="inline-flex items-center gap-1 rounded-md px-1.5 py-0.5 text-ui-sm text-foreground/90 transition-colors hover:bg-muted/50"
                  />
                }
              >
                <span>{props.autoCompactControl.activeLabel}</span>
                <ChevronDownIcon className="size-3 opacity-70" aria-hidden="true" />
              </MenuTrigger>
              <MenuPopupBase align="end" sideOffset={4} className="min-w-32">
                <MenuRadioGroup
                  value={props.autoCompactControl.value}
                  onValueChange={(value) => props.autoCompactControl?.onChange(value)}
                >
                  {props.autoCompactControl.options.map((option) => (
                    <MenuRadioItem key={option.value} value={option.value}>
                      {option.label}
                    </MenuRadioItem>
                  ))}
                </MenuRadioGroup>
              </MenuPopupBase>
            </Menu>
          </div>
          <p className="text-ui-xs leading-snug text-muted-foreground">
            Lower uses less of your limit. Claude summarizes older messages sooner.
          </p>
          {props.autoCompactControl.pendingLabel ? (
            <p className="text-ui-xs leading-snug text-muted-foreground">
              Next turn: {props.autoCompactControl.pendingLabel}
            </p>
          ) : null}
        </div>
      ) : props.showClaudeCache && props.activeWindowLabel ? (
        <div className="flex flex-col gap-0.5 px-1 text-ui-xs leading-snug text-muted-foreground">
          <div>Auto-compact target: {props.activeWindowLabel}</div>
          {props.usage?.maxTokens !== null && props.usage?.maxTokens !== undefined ? (
            <div>
              Active context limit: {formatContextWindowTokens(props.usage.maxTokens)} tokens
            </div>
          ) : null}
          {props.pendingWindowLabel ? <div>Next turn: {props.pendingWindowLabel}</div> : null}
        </div>
      ) : props.usage?.maxTokens !== null && props.usage?.maxTokens !== undefined ? (
        <div className="px-1 text-ui-xs leading-snug text-muted-foreground">
          Active context limit: {formatContextWindowTokens(props.usage.maxTokens)} tokens
          {props.pendingWindowLabel ? ` · Next turn: ${props.pendingWindowLabel}` : ""}
        </div>
      ) : null}

      {vm.usedRows.length > 0 ? (
        <div className="flex flex-col gap-0.5">
          {vm.usedRows.map((row) => (
            <CategoryRow
              key={row.id}
              row={row}
              active={row.drilldownKey !== undefined && openDrawer === row.drilldownKey}
              {...(row.drilldownKey ? { onClick: () => handleRowDrilldown(row.drilldownKey) } : {})}
            />
          ))}
        </div>
      ) : null}

      {vm.reserveAndDeferredRows.length > 0 ? (
        <div className="flex flex-col gap-0.5 border-t border-border/40 pt-1.5">
          {vm.reserveAndDeferredRows.map((row) => (
            <CategoryRow
              key={row.id}
              row={row}
              active={row.drilldownKey !== undefined && openDrawer === row.drilldownKey}
              {...(row.drilldownKey ? { onClick: () => handleRowDrilldown(row.drilldownKey) } : {})}
            />
          ))}
        </div>
      ) : null}

      {showMcpDrawer ||
      showAgentsDrawer ||
      showSkillsDrawer ||
      showMemoryDrawer ||
      showSystemToolsDrawer ||
      showSystemPromptDrawer ||
      showMessagesDrawer ||
      showNestedDrawer ? (
        <div className="flex flex-col gap-0.5 border-t border-border/40 pt-1.5">
          {showMcpDrawer ? (
            <DetailDrawer
              label="MCP tools"
              countLabel={vm.mcpToolCount}
              open={openDrawer === "mcpTools"}
              onToggle={() => toggleDrawer("mcpTools")}
            >
              {vm.mcpTools.length > 0 ? (
                <div className="flex max-h-44 flex-col gap-1 overflow-y-auto pr-1">
                  {vm.mcpTools.map((tool) => (
                    <div
                      key={`${tool.serverName}:${tool.name}`}
                      className="flex items-baseline justify-between gap-2 text-ui-xs"
                    >
                      <span className="min-w-0 truncate text-foreground/85" title={tool.name}>
                        {tool.name}
                        <span className="ml-1 text-muted-foreground/70">
                          ({tool.serverName}
                          {tool.isLoaded === false ? ", deferred" : ""})
                        </span>
                      </span>
                      <span className="shrink-0 tabular-nums text-muted-foreground">
                        {formatContextMonitorTokens(tool.tokens)}
                      </span>
                    </div>
                  ))}
                </div>
              ) : (
                <p className="text-ui-xs text-muted-foreground">
                  {props.isLoadingLiveInspection
                    ? "Loading live MCP tool breakdown..."
                    : "Start or resume the session to inspect individual MCP tool tokens."}
                </p>
              )}
            </DetailDrawer>
          ) : null}

          {showAgentsDrawer ? (
            <DetailDrawer
              label="Custom agents"
              countLabel={vm.customAgentCount}
              open={openDrawer === "agents"}
              onToggle={() => toggleDrawer("agents")}
            >
              {vm.agents.length > 0 ? (
                <div className="flex max-h-40 flex-col gap-1 overflow-y-auto pr-1">
                  {vm.agents.map((agent) => (
                    <div
                      key={`${agent.source}:${agent.agentType}`}
                      className="flex items-baseline justify-between gap-2 text-ui-xs"
                    >
                      <span className="min-w-0 truncate text-foreground/85">
                        {agent.agentType}
                        {agent.source ? (
                          <span className="ml-1 text-muted-foreground/70">({agent.source})</span>
                        ) : null}
                      </span>
                      <span className="shrink-0 tabular-nums text-muted-foreground">
                        {formatContextMonitorTokens(agent.tokens)}
                      </span>
                    </div>
                  ))}
                </div>
              ) : (
                <p className="text-ui-xs text-muted-foreground">
                  {props.isLoadingLiveInspection
                    ? "Loading custom agents..."
                    : "Resume the session to inspect per-agent prompt tokens."}
                </p>
              )}
            </DetailDrawer>
          ) : null}

          {showSkillsDrawer ? (
            <DetailDrawer
              label="Skills"
              countLabel={vm.skillCount}
              open={openDrawer === "skills"}
              onToggle={() => toggleDrawer("skills")}
            >
              {vm.skills && vm.skills.skillFrontmatter.length > 0 ? (
                <div className="flex max-h-40 flex-col gap-1 overflow-y-auto pr-1">
                  {vm.skills.skillFrontmatter.map((skill) => (
                    <div
                      key={`${skill.source}:${skill.name}`}
                      className="flex items-baseline justify-between gap-2 text-ui-xs"
                    >
                      <span className="min-w-0 truncate text-foreground/85">{skill.name}</span>
                      <span className="shrink-0 tabular-nums text-muted-foreground">
                        {formatContextMonitorTokens(skill.tokens)}
                      </span>
                    </div>
                  ))}
                </div>
              ) : (
                <p className="text-ui-xs text-muted-foreground">
                  {vm.skills
                    ? `${vm.skills.includedSkills} of ${vm.skills.totalSkills} skills included (${formatContextMonitorTokens(vm.skills.tokens)} tokens).`
                    : "Resume the session to inspect loaded skills."}
                </p>
              )}
            </DetailDrawer>
          ) : null}

          {showMemoryDrawer ? (
            <DetailDrawer
              label="Memory files"
              countLabel={vm.memoryFileCount}
              open={openDrawer === "memoryFiles"}
              onToggle={() => toggleDrawer("memoryFiles")}
            >
              {vm.memoryFiles.length > 0 ? (
                <div className="flex max-h-40 flex-col gap-1 overflow-y-auto pr-1">
                  {vm.memoryFiles.map((file) => (
                    <div
                      key={`${file.type}:${file.path}`}
                      className="flex items-baseline justify-between gap-2 text-ui-xs"
                    >
                      <span className="min-w-0 truncate text-foreground/85" title={file.path}>
                        {file.path}
                      </span>
                      <span className="shrink-0 tabular-nums text-muted-foreground">
                        {formatContextMonitorTokens(file.tokens)}
                      </span>
                    </div>
                  ))}
                </div>
              ) : (
                <p className="text-ui-xs text-muted-foreground">
                  Resume the session to inspect loaded memory files.
                </p>
              )}
            </DetailDrawer>
          ) : null}

          {showSystemToolsDrawer && openDrawer === "systemTools" ? (
            <DetailDrawer
              label="System tools"
              countLabel={vm.systemTools.length + vm.deferredBuiltinTools.length}
              open={true}
              onToggle={() => toggleDrawer("systemTools")}
            >
              <div className="flex max-h-40 flex-col gap-1 overflow-y-auto pr-1">
                {vm.systemTools.map((tool) => (
                  <div
                    key={`sys:${tool.name}`}
                    className="flex items-baseline justify-between gap-2 text-ui-xs"
                  >
                    <span className="min-w-0 truncate text-foreground/85">{tool.name}</span>
                    <span className="shrink-0 tabular-nums text-muted-foreground">
                      {formatContextMonitorTokens(tool.tokens)}
                    </span>
                  </div>
                ))}
                {vm.deferredBuiltinTools.map((tool) => (
                  <div
                    key={`def:${tool.name}`}
                    className="flex items-baseline justify-between gap-2 text-ui-xs"
                  >
                    <span className="min-w-0 truncate text-muted-foreground">
                      {tool.name} (deferred)
                    </span>
                    <span className="shrink-0 tabular-nums text-muted-foreground">
                      {formatContextMonitorTokens(tool.tokens)}
                    </span>
                  </div>
                ))}
              </div>
            </DetailDrawer>
          ) : null}

          {showSystemPromptDrawer && openDrawer === "systemPrompt" ? (
            <DetailDrawer
              label="System prompt sections"
              countLabel={vm.systemPromptSections.length}
              open={true}
              onToggle={() => toggleDrawer("systemPrompt")}
            >
              <div className="flex max-h-40 flex-col gap-1 overflow-y-auto pr-1">
                {vm.systemPromptSections.map((section) => (
                  <div
                    key={section.name}
                    className="flex items-baseline justify-between gap-2 text-ui-xs"
                  >
                    <span className="min-w-0 truncate text-foreground/85">{section.name}</span>
                    <span className="shrink-0 tabular-nums text-muted-foreground">
                      {formatContextMonitorTokens(section.tokens)}
                    </span>
                  </div>
                ))}
              </div>
            </DetailDrawer>
          ) : null}

          {showMessagesDrawer && openDrawer === "messages" && vm.messageBreakdown ? (
            <DetailDrawer
              label="Messages breakdown"
              countLabel={formatContextMonitorTokens(
                vm.messageBreakdown.userMessageTokens +
                  vm.messageBreakdown.assistantMessageTokens +
                  vm.messageBreakdown.toolCallTokens +
                  vm.messageBreakdown.toolResultTokens +
                  vm.messageBreakdown.attachmentTokens,
              )}
              open={true}
              onToggle={() => toggleDrawer("messages")}
            >
              <div className="flex flex-col gap-1 text-ui-xs">
                {[
                  ["User messages", vm.messageBreakdown.userMessageTokens],
                  ["Assistant messages", vm.messageBreakdown.assistantMessageTokens],
                  ["Tool calls", vm.messageBreakdown.toolCallTokens],
                  ["Tool results", vm.messageBreakdown.toolResultTokens],
                  ["Attachments", vm.messageBreakdown.attachmentTokens],
                ]
                  .filter(([, tokens]) => (tokens as number) > 0)
                  .map(([label, tokens]) => (
                    <div
                      key={label as string}
                      className="flex items-baseline justify-between gap-2"
                    >
                      <span className="text-foreground/85">{label}</span>
                      <span className="tabular-nums text-muted-foreground">
                        {formatContextMonitorTokens(tokens as number)}
                      </span>
                    </div>
                  ))}
              </div>
            </DetailDrawer>
          ) : null}

          {showNestedDrawer ? (
            <DetailDrawer
              label="Nested sessions"
              countLabel={nestedSessions.length}
              open={openDrawer === "nestedSessions"}
              onToggle={() => toggleDrawer("nestedSessions")}
            >
              <div className="flex max-h-52 flex-col gap-1.5 overflow-y-auto pr-1">
                {nestedSessions.map((session) => (
                  <NestedSessionRow
                    key={session.threadId}
                    session={session}
                    {...(props.onOpenNestedSession ? { onOpen: props.onOpenNestedSession } : {})}
                  />
                ))}
              </div>
            </DetailDrawer>
          ) : null}
        </div>
      ) : null}

      {((props.usage?.totalProcessedTokens ?? null) !== null &&
        (props.usage?.totalProcessedTokens ?? 0) > (props.usage?.usedTokens ?? 0)) ||
      (props.cumulativeCostUsd !== null && props.cumulativeCostUsd !== undefined) ? (
        <div className="flex flex-col gap-0.5 border-t border-border/40 px-1 pt-1.5 text-ui-xs text-muted-foreground">
          {(props.usage?.totalProcessedTokens ?? null) !== null &&
          (props.usage?.totalProcessedTokens ?? 0) > (props.usage?.usedTokens ?? 0) ? (
            <div className="flex items-baseline justify-between gap-2">
              <span>
                {props.usage?.tokenAccountingVersion === 1
                  ? "Estimated total processed"
                  : "Total processed"}
              </span>
              <span className="tabular-nums">
                {formatContextMonitorTokens(props.usage?.totalProcessedTokens ?? 0)}
              </span>
            </div>
          ) : null}
          {props.cumulativeCostUsd !== null && props.cumulativeCostUsd !== undefined ? (
            <div className="flex items-baseline justify-between gap-2">
              <span>Session cost</span>
              <span className="tabular-nums">{formatCostUsd(props.cumulativeCostUsd)}</span>
            </div>
          ) : null}
        </div>
      ) : null}

      {props.usage?.claudeCache || props.showClaudeCache ? (
        <div className="border-t border-border/40 px-1 pt-1.5">
          <ClaudeCacheDetails observation={props.usage?.claudeCache ?? undefined} nowMs={nowMs} />
        </div>
      ) : null}

      {props.compactAction ? (
        <div className="flex flex-col gap-1.5 border-t border-border/40 px-1 pt-2">
          <Button
            type="button"
            variant="outline"
            size="sm"
            disabled={
              props.compactAction.disabledReason !== null || props.compactAction.isSubmitting
            }
            onClick={() => {
              void props.compactAction?.onCompact();
            }}
          >
            {props.compactAction.isSubmitting ? "Starting compaction..." : "Compact now"}
          </Button>
          <p className="text-ui-xs leading-snug text-muted-foreground">
            {props.compactAction.disabledReason ??
              "Compaction processes this conversation and consumes usage. Later turns use its summary."}
          </p>
        </div>
      ) : null}
    </div>
  );

  if (!collapsible) {
    return (
      <div className={cn("flex flex-col gap-2", props.className)}>
        <div className="flex items-center justify-between gap-2 px-1">
          <span className="text-ui-sm font-medium text-muted-foreground">Context</span>
          {props.onRefreshLiveInspection ? (
            <button
              type="button"
              onClick={props.onRefreshLiveInspection}
              disabled={props.isLoadingLiveInspection}
              aria-label="Refresh context breakdown"
              className="inline-flex items-center justify-center rounded p-0.5 text-muted-foreground/75 transition-colors hover:bg-muted/50 hover:text-foreground disabled:opacity-50"
            >
              <RefreshCwIcon
                className={cn("size-3", props.isLoadingLiveInspection && "animate-spin")}
                aria-hidden="true"
              />
            </button>
          ) : null}
        </div>
        {body}
      </div>
    );
  }

  return (
    <Collapsible
      open={sectionOpen}
      onOpenChange={setSectionOpen}
      className={cn("flex flex-col", props.className)}
    >
      <div className="flex items-center justify-between gap-1">
        <CollapsibleTrigger className="flex flex-1 items-center gap-1.5 rounded-lg px-2 py-1 text-left outline-none transition-colors hover:bg-[var(--color-background-button-secondary-hover)]">
          <span className="text-ui-sm font-medium text-[var(--color-text-foreground)]">
            Context
          </span>
          <DisclosureChevron
            open={sectionOpen}
            className="size-3 shrink-0 text-[var(--color-text-foreground-secondary)] opacity-70"
          />
        </CollapsibleTrigger>
        {sectionOpen && props.onRefreshLiveInspection ? (
          <button
            type="button"
            onClick={props.onRefreshLiveInspection}
            disabled={props.isLoadingLiveInspection}
            aria-label="Refresh context breakdown"
            className="mr-1 inline-flex items-center justify-center rounded p-1 text-muted-foreground/75 transition-colors hover:bg-muted/50 hover:text-foreground disabled:opacity-50"
          >
            <RefreshCwIcon
              className={cn("size-3", props.isLoadingLiveInspection && "animate-spin")}
              aria-hidden="true"
            />
          </button>
        ) : null}
      </div>
      <CollapsiblePanel>
        <div className="px-1 pt-1 pb-1.5">{body}</div>
      </CollapsiblePanel>
    </Collapsible>
  );
}
