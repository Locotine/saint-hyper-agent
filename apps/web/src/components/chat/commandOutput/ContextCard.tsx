// FILE: ContextCard.tsx
// Purpose: The context card for `/context`: a ring with used / max tokens, Claude's
//          per-category bars, and Claude's long detail tables (skills, custom agents, MCP
//          tools) folded behind disclosures. Antigravity only reports a total, so its card
//          shows the ring alone.
// Layer: Chat transcript component

import { formatContextWindowTokens } from "~/lib/contextWindow";
import type { CommandOutputTable, ContextReport } from "~/lib/commandOutput";

import { railUsageRingTone } from "../../AppRailUsage.logic";
import {
  CardSection,
  CommandCard,
  DisclosureToggle,
  HandledInAppNote,
  RawTextDisclosure,
  RingItem,
  ShareBarRow,
} from "./primitives";

function roundPercent(value: number): number {
  return value < 10 ? Math.round(value * 10) / 10 : Math.round(value);
}

function DetailTable({ table }: { table: CommandOutputTable }) {
  return (
    <div className="max-h-72 overflow-auto rounded-lg border border-[color:var(--color-border)]">
      <table className="w-full text-left text-ui-sm">
        <thead className="sticky top-0 bg-muted/60 text-muted-foreground">
          <tr>
            {table.headers.map((header) => (
              <th key={header} className="px-2.5 py-1 font-medium">
                {header}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {table.rows.map((row, rowIndex) => (
            // oxlint-disable-next-line react/no-array-index-key -- rows may repeat
            <tr key={rowIndex} className="border-t border-[color:var(--color-border)]">
              {row.map((cell, cellIndex) => (
                <td
                  // oxlint-disable-next-line react/no-array-index-key -- cells may repeat
                  key={cellIndex}
                  className="px-2.5 py-1 tabular-nums text-foreground"
                >
                  {cell}
                </td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

export interface ContextCardViewProps {
  model: string | null;
  usedTokens: number | null;
  maxTokens: number | null;
  usedPercent: number | null;
  report?: ContextReport | null;
  /** Shown when the provider has no per-category breakdown. */
  note?: string | null;
  handledCommand?: string | null;
  rawText?: string | null;
}

export function ContextCardView(props: ContextCardViewProps) {
  const report = props.report ?? null;
  const usedPercent =
    props.usedPercent ??
    (props.usedTokens !== null && props.maxTokens
      ? Math.min(100, (props.usedTokens / props.maxTokens) * 100)
      : null);
  const percent = usedPercent === null ? null : roundPercent(usedPercent);
  const usedLabel =
    report?.usedLabel ??
    (props.usedTokens !== null ? formatContextWindowTokens(props.usedTokens) : null);
  const maxLabel =
    report?.maxLabel ??
    (props.maxTokens !== null ? formatContextWindowTokens(props.maxTokens) : null);
  const headline = usedLabel ? (maxLabel ? `${usedLabel} / ${maxLabel}` : usedLabel) : "—";
  const detail = [
    percent !== null ? `${percent}% used` : null,
    report?.autocompactBuffer ? `auto-compact keeps ${report.autocompactBuffer.tokensLabel}` : null,
  ]
    .filter(Boolean)
    .join(" · ");
  const categories = [...(report?.categories ?? [])]
    .filter((category) => (category.tokens ?? 0) > 0)
    .toSorted((left, right) => (right.tokens ?? 0) - (left.tokens ?? 0));
  const largest = categories[0]?.tokens ?? 0;

  return (
    <div className="my-1 space-y-2">
      <CommandCard ariaLabel="Context" title="Context" subtitle={props.model}>
        <CardSection>
          <RingItem
            ring={{
              label: "Context",
              headline,
              usedPercent: percent,
              detail: detail || null,
              tone: percent === null ? null : railUsageRingTone(100 - percent),
            }}
          />
        </CardSection>
        {categories.length > 0 ? (
          <CardSection label="By category">
            <div className="space-y-1">
              {categories.map((category) => (
                <ShareBarRow
                  key={category.name}
                  name={category.name}
                  percent={largest > 0 ? ((category.tokens ?? 0) / largest) * 100 : 0}
                  value={category.tokensLabel}
                />
              ))}
            </div>
          </CardSection>
        ) : props.note ? (
          <CardSection>
            <p className="text-ui-sm text-muted-foreground">{props.note}</p>
          </CardSection>
        ) : null}
        {report && report.details.length > 0 ? (
          <CardSection label="Details">
            <div className="space-y-1.5">
              {report.details.map((table) => (
                <DisclosureToggle
                  key={table.title}
                  openLabel={`${table.title} · ${table.rows.length}`}
                  closedLabel={`${table.title} · ${table.rows.length}`}
                >
                  <DetailTable table={table} />
                </DisclosureToggle>
              ))}
            </div>
          </CardSection>
        ) : null}
      </CommandCard>
      {props.handledCommand ? (
        <HandledInAppNote command={props.handledCommand} quota={false} />
      ) : null}
      {props.rawText ? <RawTextDisclosure text={props.rawText} /> : null}
    </div>
  );
}
