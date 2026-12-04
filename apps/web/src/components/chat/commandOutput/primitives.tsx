// FILE: primitives.tsx
// Purpose: Building blocks shared by the transcript's command-output cards (usage, context,
//          MCP, model/config): the card frame, section labels, usage rings, share bars,
//          chips, a row list that collapses after a few rows, the original-text disclosure
//          and the "handled in the app" note.
// Layer: Chat transcript components
// Depends on: the shared ring pieces (UsageRing), UsageProgressTrack, Badge and the
//             disclosure primitives, so these cards match the rest of the app.

import { useState, type ReactNode } from "react";

import { InfoIcon } from "~/lib/icons";
import { cn } from "~/lib/utils";

import type { RailUsageRingTone } from "../../AppRailUsage.logic";
import { Badge } from "../../ui/badge";
import { DisclosureChevron } from "../../ui/DisclosureChevron";
import { DisclosureRegion } from "../../ui/DisclosureRegion";
import { USAGE_RING_TONE_CLASS_NAME, UsageRingCircles } from "../../UsageRing";
import { UsageProgressTrack } from "../../UsageProgressTrack";

export const SECTION_LABEL_CLASS_NAME =
  "text-ui-xs font-medium tracking-wide text-muted-foreground";
export const SECTION_CLASS_NAME =
  "space-y-2 border-t border-[color:var(--color-border)] px-3.5 py-3";
const DISCLOSURE_BUTTON_CLASS_NAME =
  "flex items-center gap-1 text-ui-sm text-muted-foreground transition-colors hover:text-foreground";

const PRIMARY_RING = { size: 40, stroke: 4 };
const COMPACT_RING = { size: 28, stroke: 3 };

export const numberFormat = new Intl.NumberFormat();

/** Card frame: a titled header with an optional subtitle, then bordered sections. */
export function CommandCard({
  title,
  subtitle,
  ariaLabel,
  children,
}: {
  title: ReactNode;
  subtitle?: ReactNode;
  ariaLabel: string;
  children?: ReactNode;
}) {
  return (
    <section
      aria-label={ariaLabel}
      className="overflow-hidden rounded-xl border border-[color:var(--color-border)]"
    >
      <div className="flex flex-wrap items-baseline justify-between gap-x-3 gap-y-0.5 bg-muted/40 px-3.5 py-2.5">
        <span className="text-ui font-semibold text-foreground">{title}</span>
        {subtitle ? <span className="text-ui-sm text-muted-foreground">{subtitle}</span> : null}
      </div>
      {children}
    </section>
  );
}

export function CardSection({
  label,
  badge,
  className,
  children,
}: {
  label?: ReactNode;
  badge?: ReactNode;
  className?: string;
  children: ReactNode;
}) {
  return (
    <div className={cn(SECTION_CLASS_NAME, className)}>
      {label ? (
        <div className="flex items-center gap-2">
          <span className={SECTION_LABEL_CLASS_NAME}>{label}</span>
          {badge}
        </div>
      ) : null}
      {children}
    </div>
  );
}

export interface RingItemModel {
  readonly label: string;
  readonly usedPercent: number | null;
  readonly detail: string | null;
  readonly tone: RailUsageRingTone | null;
  /** Big line next to the ring; defaults to the percent. */
  readonly headline?: string;
}

/** A usage ring with its percent (or headline), label and detail beside it. */
export function RingItem({ ring, compact = false }: { ring: RingItemModel; compact?: boolean }) {
  const geometry = compact ? COMPACT_RING : PRIMARY_RING;
  const percentLabel = ring.usedPercent === null ? "—" : `${ring.usedPercent}%`;
  return (
    <div
      className="flex min-w-0 items-center gap-2.5"
      role="group"
      aria-label={
        ring.usedPercent === null
          ? `${ring.label}: unavailable`
          : `${ring.label}: ${ring.usedPercent}% used${ring.detail ? `, ${ring.detail}` : ""}`
      }
    >
      <svg
        viewBox={`0 0 ${geometry.size} ${geometry.size}`}
        width={geometry.size}
        height={geometry.size}
        className="-rotate-90 shrink-0 text-muted-foreground"
        fill="none"
        aria-hidden
      >
        <UsageRingCircles
          size={geometry.size}
          strokeWidth={geometry.stroke}
          radius={(geometry.size - geometry.stroke) / 2}
          percent={ring.usedPercent ?? 0}
          strokeClassName={ring.tone ? USAGE_RING_TONE_CLASS_NAME[ring.tone].stroke : undefined}
        />
      </svg>
      <div className="min-w-0 leading-tight">
        <div
          className={cn(
            "font-semibold tabular-nums text-foreground",
            compact ? "text-ui" : "text-ui-lg",
          )}
        >
          {ring.headline ?? percentLabel}
        </div>
        <div className="truncate text-ui-sm text-foreground">{ring.label}</div>
        {ring.detail ? (
          <div className="truncate text-ui-xs tabular-nums text-muted-foreground">
            {ring.detail}
          </div>
        ) : null}
      </div>
    </div>
  );
}

/** Name, a share bar and a value; `percent` sets the bar's fill. */
export function ShareBarRow({
  name,
  percent,
  value,
  trailing,
  fillClassName = "bg-primary",
}: {
  name: ReactNode;
  percent: number;
  value: ReactNode;
  trailing?: ReactNode;
  fillClassName?: string;
}) {
  return (
    <div
      className={cn(
        "grid items-center gap-3 text-ui-sm",
        trailing
          ? "grid-cols-[minmax(0,12rem)_minmax(0,1fr)_3rem_auto]"
          : "grid-cols-[minmax(0,12rem)_minmax(0,1fr)_3rem]",
      )}
    >
      <span className="truncate text-foreground">{name}</span>
      <UsageProgressTrack
        label={`${typeof name === "string" ? name : "Share"}`}
        remainingPercent={percent}
        className="h-1.5 bg-muted/80"
        fillClassName={fillClassName}
        markerClassName={fillClassName}
      />
      <span className="text-right tabular-nums text-muted-foreground">{value}</span>
      {trailing ? (
        <span className="whitespace-nowrap text-ui-xs tabular-nums text-muted-foreground">
          {trailing}
        </span>
      ) : null}
    </div>
  );
}

export function Chip({ children, muted = false }: { children: ReactNode; muted?: boolean }) {
  return (
    <Badge
      variant="outline"
      size="lg"
      className={cn("gap-1.5 font-normal", muted && "text-muted-foreground")}
    >
      {children}
    </Badge>
  );
}

// Inline `/command` mentions render as code, the way markdown would show them.
export function renderCommandText(text: string): ReactNode {
  const parts = text.split(/(?<=^|\s)(\/[a-z][\w:-]*)/);
  return parts.map((part, index) =>
    index % 2 === 1 ? (
      // oxlint-disable-next-line react/no-array-index-key -- split parts have no identity
      <code key={index} className="rounded-sm bg-muted px-1 font-mono text-ui-sm text-foreground">
        {part}
      </code>
    ) : (
      part
    ),
  );
}

/** A disclosure toggle with its region; reuses the shared disclosure motion. */
export function DisclosureToggle({
  openLabel,
  closedLabel,
  children,
  contentClassName = "pt-2",
}: {
  openLabel: ReactNode;
  closedLabel: ReactNode;
  children: ReactNode;
  contentClassName?: string;
}) {
  const [open, setOpen] = useState(false);
  return (
    <div>
      <button
        type="button"
        aria-expanded={open}
        onClick={() => setOpen((value) => !value)}
        className={DISCLOSURE_BUTTON_CLASS_NAME}
      >
        <DisclosureChevron open={open} className="size-3" />
        {open ? openLabel : closedLabel}
      </button>
      <DisclosureRegion open={open} contentClassName={contentClassName}>
        {children}
      </DisclosureRegion>
    </div>
  );
}

/** Shows the first `visibleCount` rows and folds the rest behind "N more". */
export function CollapsibleRows<T>({
  rows,
  visibleCount,
  renderRow,
  className,
}: {
  rows: ReadonlyArray<T>;
  visibleCount: number;
  renderRow: (row: T, index: number) => ReactNode;
  className?: string;
}) {
  const head = rows.slice(0, visibleCount);
  const rest = rows.slice(visibleCount);
  return (
    <div className={className}>
      {head.map(renderRow)}
      {rest.length > 0 ? (
        <div className="pt-1">
          <DisclosureToggle
            openLabel="Show fewer"
            closedLabel={`${rest.length} more`}
            contentClassName="pt-1"
          >
            <div className={className}>
              {rest.map((row, index) => renderRow(row, index + visibleCount))}
            </div>
          </DisclosureToggle>
        </div>
      ) : null}
    </div>
  );
}

export function RawTextDisclosure({ text }: { text: string }) {
  return (
    <DisclosureToggle openLabel="Hide original text" closedLabel="Show original text">
      <pre className="overflow-x-auto whitespace-pre-wrap break-words rounded-lg bg-muted/40 px-3 py-2 font-mono text-ui-sm text-foreground">
        {text}
      </pre>
    </DisclosureToggle>
  );
}

/** The blue note on results Saint produced itself instead of asking the model. */
export function HandledInAppNote({ command, quota }: { command: string; quota: boolean }) {
  return (
    <p className="flex items-start gap-1.5 rounded-lg border border-info/25 bg-info/8 px-3 py-2 text-ui-sm text-info-foreground">
      <InfoIcon className="mt-0.5 size-3.5 shrink-0" aria-hidden="true" />
      <span>
        Saint handled <code className="font-mono">/{command}</code> in the app instead of sending it
        to the model{quota ? ", so it used no quota" : ""}.
      </span>
    </p>
  );
}

/** A compact hint row with an action, e.g. for commands only the terminal offers. */
export function HintRow({ children, action }: { children: ReactNode; action?: ReactNode }) {
  return (
    <div className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-[color:var(--color-border)] bg-muted/30 px-3 py-2 text-ui-sm text-foreground">
      <span className="flex min-w-0 items-center gap-1.5">
        <InfoIcon className="size-3.5 shrink-0 text-muted-foreground" aria-hidden="true" />
        <span className="min-w-0">{children}</span>
      </span>
      {action}
    </div>
  );
}

export function SourceBadge({ children }: { children: ReactNode }) {
  return (
    <Badge variant="info" size="sm" className="font-normal">
      {children}
    </Badge>
  );
}
