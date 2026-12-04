// FILE: UsageCard.tsx
// Purpose: The usage card for `/usage`, `/cost` (Claude) and `/usage`, `/quota`, `/credits`
//          (Antigravity): Context / 5h / Weekly rings, Antigravity's per-model-group bars,
//          and "What's contributing" (Claude's own report, or Saint's count of its own
//          Antigravity threads on this machine).
// Layer: Chat transcript component
// Depends on: usageRings.logic (the app-rail window pickers and tones), the shared
//             provider-usage model for live rows, and the command-card primitives.

import type { ProviderKind } from "@saint/contracts";
import { providerUsageDisplayName } from "@saint/shared/providerUsage";
import { useContext, useState } from "react";

import type { AppContributionWindow } from "~/lib/appSlashCommandResult";
import type {
  ClaudeUsageReport,
  ClaudeUsageTopList,
  ClaudeUsageWindow,
} from "~/lib/claudeUsageReport";
import type { OpenUsageUsageLine } from "~/lib/openUsageRateLimits";
import {
  deriveProviderUsageDisplayRow,
  type ProviderUsageDisplayRow,
} from "~/lib/providerUsageDisplay";
import type { VisibleRateLimitRow } from "~/lib/rateLimits";

import { useProviderUsageMenuModel } from "../../ProviderUsageMenuControl";
import { SettingsSegmentedControl } from "../../settings/SettingsSegmentedControl";
import { USAGE_RING_TONE_CLASS_NAME } from "../../UsageRing";
import { CommandOutputContext } from "./commandOutputContext";
import {
  CardSection,
  Chip,
  CommandCard,
  HandledInAppNote,
  RawTextDisclosure,
  renderCommandText,
  RingItem,
  SECTION_LABEL_CLASS_NAME,
  ShareBarRow,
  SourceBadge,
  numberFormat,
} from "./primitives";
import {
  deriveUsageGroupRows,
  deriveUsageReportRings,
  type UsageContextInput,
} from "./usageRings.logic";

function plural(count: number, one: string, many: string): string {
  return `${numberFormat.format(count)} ${count === 1 ? one : many}`;
}

function reportWindowLabel(window: ClaudeUsageWindow): string {
  const parts = [window.label];
  if (window.requests !== null) parts.push(`${numberFormat.format(window.requests)} req`);
  if (window.sessions !== null) parts.push(plural(window.sessions, "session", "sessions"));
  return parts.join(" · ");
}

function ChipList({ label, list }: { label: string; list: ClaudeUsageTopList | null }) {
  if (!list || (list.items.length === 0 && list.moreCount === null)) return null;
  return (
    <div className="space-y-1.5">
      <div className={SECTION_LABEL_CLASS_NAME}>{label}</div>
      <div className="flex flex-wrap gap-1.5">
        {list.items.map((item) => (
          <Chip key={item.name}>
            <span>{item.name}</span>
            {item.percent !== null ? (
              <span className="tabular-nums text-muted-foreground">{item.percent}%</span>
            ) : null}
          </Chip>
        ))}
        {list.moreCount !== null ? <Chip muted>+{list.moreCount} more</Chip> : null}
      </div>
    </div>
  );
}

function BarList({ label, list }: { label: string; list: ClaudeUsageTopList | null }) {
  if (!list || (list.items.length === 0 && list.moreCount === null)) return null;
  return (
    <div className="space-y-1.5">
      <div className={SECTION_LABEL_CLASS_NAME}>{label}</div>
      <div className="space-y-1">
        {list.items.map((item) => (
          <ShareBarRow
            key={item.name}
            name={item.name}
            percent={item.percent ?? 0}
            value={item.percent !== null ? `${item.percent}%` : "—"}
          />
        ))}
      </div>
      {list.moreCount !== null ? (
        <div className="flex">
          <Chip muted>+{list.moreCount} more</Chip>
        </div>
      ) : null}
    </div>
  );
}

function TipList({ tips }: { tips: ReadonlyArray<{ percent: number; text: string }> }) {
  if (tips.length === 0) return null;
  return (
    <ul className="space-y-1">
      {tips.map((tip) => (
        <li
          key={`${tip.percent}:${tip.text}`}
          className="grid grid-cols-[3rem_minmax(0,1fr)] gap-2 text-ui leading-snug"
        >
          <span className="font-medium tabular-nums text-foreground">{tip.percent}%</span>
          <span className="min-w-0 text-foreground">{renderCommandText(tip.text)}</span>
        </li>
      ))}
    </ul>
  );
}

function ReportContributions({ report }: { report: ClaudeUsageReport }) {
  const [selected, setSelected] = useState("0");
  if (report.windows.length === 0) return null;
  const windowIndex = Math.min(Number(selected), report.windows.length - 1);
  const activeWindow = report.windows[windowIndex]!;
  return (
    <CardSection label={report.contributionsTitle ?? "What's contributing to your usage?"}>
      {report.windows.length > 1 ? (
        <SettingsSegmentedControl
          value={String(windowIndex)}
          onValueChange={setSelected}
          ariaLabel="Usage window"
          options={report.windows.map((entry, index) => ({
            value: String(index),
            label: reportWindowLabel(entry),
          }))}
        />
      ) : (
        <div className="text-ui-sm text-muted-foreground">{reportWindowLabel(activeWindow)}</div>
      )}
      <TipList tips={activeWindow.tips} />
      <div className="space-y-2.5 pt-1">
        <ChipList label="Top skills" list={activeWindow.topSkills} />
        <BarList label="Top subagents" list={activeWindow.topSubagents} />
        <ChipList label="Top MCP servers" list={activeWindow.topMcpServers} />
      </div>
    </CardSection>
  );
}

function saintWindowLabel(window: AppContributionWindow): string {
  return [
    window.window === "24h" ? "Last 24h" : "Last 7d",
    plural(window.turnCount, "turn", "turns"),
    plural(window.sessionCount, "session", "sessions"),
  ].join(" · ");
}

function SaintContributions({ windows }: { windows: ReadonlyArray<AppContributionWindow> | null }) {
  const [selected, setSelected] = useState("0");
  const label = "What's contributing to your usage?";
  const badge = <SourceBadge>Saint-computed</SourceBadge>;
  if (!windows || windows.length === 0) {
    return (
      <CardSection label={label} badge={badge}>
        <p className="text-ui-sm text-muted-foreground">
          Saint could not count its Antigravity threads on this machine for this report.
        </p>
      </CardSection>
    );
  }
  const windowIndex = Math.min(Number(selected), windows.length - 1);
  const activeWindow = windows[windowIndex]!;
  const tips = [
    { percent: Math.round(activeWindow.longSessionPercent), text: "came from long sessions" },
    { percent: Math.round(activeWindow.highContextPercent), text: "ran at more than 150k context" },
  ].filter((tip) => tip.percent > 0);
  return (
    <CardSection label={label} badge={badge}>
      <SettingsSegmentedControl
        value={String(windowIndex)}
        onValueChange={setSelected}
        ariaLabel="Usage window"
        options={windows.map((entry, index) => ({
          value: String(index),
          label: saintWindowLabel(entry),
        }))}
      />
      {activeWindow.turnCount === 0 ? (
        <p className="text-ui-sm text-muted-foreground">No Antigravity turns in this window.</p>
      ) : (
        <>
          <TipList tips={tips} />
          {activeWindow.peakConcurrentSessions > 1 ? (
            <p className="text-ui-sm text-muted-foreground">
              Up to {activeWindow.peakConcurrentSessions} sessions ran at once.
            </p>
          ) : null}
          <div className="space-y-2.5 pt-1">
            {activeWindow.topProjects.length > 0 ? (
              <div className="space-y-1.5">
                <div className={SECTION_LABEL_CLASS_NAME}>Top projects</div>
                <div className="space-y-1">
                  {activeWindow.topProjects.map((share) => (
                    <ShareBarRow
                      key={share.name}
                      name={share.name}
                      percent={share.percent}
                      value={`${Math.round(share.percent)}%`}
                    />
                  ))}
                </div>
              </div>
            ) : null}
            {activeWindow.topModels.length > 0 ? (
              <div className="space-y-1.5">
                <div className={SECTION_LABEL_CLASS_NAME}>Top models</div>
                <div className="flex flex-wrap gap-1.5">
                  {activeWindow.topModels.map((share) => (
                    <Chip key={share.name}>
                      <span>{share.name}</span>
                      <span className="tabular-nums text-muted-foreground">
                        {Math.round(share.percent)}%
                      </span>
                    </Chip>
                  ))}
                </div>
              </div>
            ) : null}
          </div>
        </>
      )}
    </CardSection>
  );
}

export interface UsageCardViewProps {
  provider: ProviderKind;
  report: ClaudeUsageReport | null;
  liveRows: ReadonlyArray<ProviderUsageDisplayRow>;
  context: UsageContextInput | null;
  planName?: string | null;
  usageLines?: ReadonlyArray<OpenUsageUsageLine>;
  notice?: string | null;
  /** Saint-computed contributions (Antigravity); undefined hides the section. */
  saintContributions?: ReadonlyArray<AppContributionWindow> | null;
  rawText?: string | null;
  handledCommand?: string | null;
}

export function UsageCardView(props: UsageCardViewProps) {
  const { provider, report } = props;
  const rings = deriveUsageReportRings({
    provider,
    report,
    liveRows: props.liveRows,
    context: props.context,
  });
  const groupRows = deriveUsageGroupRows(provider, props.liveRows);
  const timezone = report?.timezone ?? null;
  const plan = report?.planLabel ?? props.planName ?? report?.headerLines.join(" ") ?? null;
  const subtitle = [plan, timezone].filter((part) => part && part.length > 0).join(" · ");
  const footnote = report?.contributionsNote ?? null;

  return (
    <div className="my-1 space-y-2">
      <CommandCard
        ariaLabel={`${providerUsageDisplayName(provider)} usage`}
        title={`${providerUsageDisplayName(provider)} usage`}
        subtitle={subtitle || null}
      >
        <CardSection label="Limits">
          <div className="flex flex-wrap gap-x-6 gap-y-3">
            {rings.primary.map((ring) => (
              <RingItem key={ring.id} ring={ring} />
            ))}
          </div>
          {rings.extra.length > 0 ? (
            <div className="flex flex-wrap gap-x-5 gap-y-2 pt-1">
              {rings.extra.map((ring) => (
                <RingItem key={ring.id} ring={ring} compact />
              ))}
            </div>
          ) : null}
        </CardSection>
        {groupRows.length > 0 ? (
          <CardSection label="By model group">
            <div className="space-y-1">
              {groupRows.map((row) => (
                <ShareBarRow
                  key={row.id}
                  name={row.label}
                  percent={row.usedPercent}
                  value={`${row.usedPercent}%`}
                  trailing={row.resetText}
                  fillClassName={USAGE_RING_TONE_CLASS_NAME[row.tone].dot}
                />
              ))}
            </div>
            {(props.usageLines?.length ?? 0) > 0 || props.notice ? (
              <p className="text-ui-sm text-muted-foreground">
                {[
                  ...(props.usageLines ?? []).map((line) => `${line.label}: ${line.value}`),
                  ...(props.notice ? [props.notice] : []),
                ].join(" · ")}
              </p>
            ) : null}
          </CardSection>
        ) : null}
        {report ? <ReportContributions report={report} /> : null}
        {props.saintContributions !== undefined ? (
          <SaintContributions windows={props.saintContributions} />
        ) : null}
        {report && report.extraLines.length > 0 ? (
          <CardSection className="space-y-0.5">
            {report.extraLines.map((line, index) => (
              // oxlint-disable-next-line react/no-array-index-key -- lines may repeat
              <p key={`${index}:${line}`} className="text-ui-sm text-muted-foreground">
                {line}
              </p>
            ))}
          </CardSection>
        ) : null}
      </CommandCard>
      {footnote ? <p className="px-0.5 text-ui-xs text-muted-foreground">{footnote}</p> : null}
      {props.handledCommand ? <HandledInAppNote command={props.handledCommand} quota /> : null}
      {props.rawText ? <RawTextDisclosure text={props.rawText} /> : null}
    </div>
  );
}

/** A provider reply (Claude's `/usage` or `/cost`) shown with live rings for the thread. */
export function LiveUsageCard({
  report,
  rawText,
  provider: providerProp,
  fallbackRows,
}: {
  report: ClaudeUsageReport | null;
  rawText: string;
  provider?: ProviderKind;
  /** Rows printed in the reply itself, used when live usage is unavailable. */
  fallbackRows?: ReadonlyArray<VisibleRateLimitRow>;
}) {
  const thread = useContext(CommandOutputContext);
  const provider: ProviderKind = providerProp ?? "claudeAgent";
  const usageModel = useProviderUsageMenuModel(provider, {
    instanceId: thread?.provider === provider ? thread.providerInstanceId : undefined,
  });
  const contextWindow = thread?.provider === provider ? (thread?.contextWindow ?? null) : null;
  const liveRows =
    usageModel.rows.length > 0 || !fallbackRows
      ? usageModel.rows
      : fallbackRows.map(deriveProviderUsageDisplayRow);
  return (
    <UsageCardView
      provider={provider}
      report={report}
      liveRows={liveRows}
      context={
        contextWindow
          ? {
              usedTokens: contextWindow.usedTokens,
              maxTokens: contextWindow.maxTokens ?? null,
              usedPercent: contextWindow.usedPercentage,
            }
          : null
      }
      usageLines={provider === "antigravity" ? usageModel.usageLines : []}
      rawText={rawText}
    />
  );
}
