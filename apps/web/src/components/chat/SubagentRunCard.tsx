// FILE: SubagentRunCard.tsx
// Purpose: The transcript card a turn's subagents fold into, at the point the
// parent launched them: a header ("2 subagents · 1 running · 12s", Stop all) and
// one unboxed line per subagent (name, role, model, live state, or the
// past-tense outcome with a one-line result), and under a live one what it is
// doing now. Nested subagents sit collapsed under the row that launched them.
// Cards start folded; a live one still says what its subagents are doing.
// Layer: Chat transcript UI
// Exports: SubagentRunCard, SubagentIdentityLine

import { ThreadId } from "@saint/contracts";
import { pluralize } from "@saint/shared/text";
import { Fragment, useEffect, useMemo, useRef, useState, type ReactNode } from "react";

import { useNowMs } from "~/hooks/useNowMs";
import { deriveLatestContextWindowState } from "~/lib/contextWindow";
import {
  BackgroundTrayIcon,
  ChatBubbleIcon,
  CheckIcon,
  ChevronRightIcon,
  CircleAlertIcon,
  CircleCheckIcon,
  StopIcon,
} from "~/lib/icons";
import { subagentStatusTextToneClassName } from "~/lib/subagentPresentation";
import { cn } from "~/lib/utils";
import { retainThreadDetailSubscription } from "../../threadDetailSubscriptionRetention";
import type { WorkLogEntry } from "../../session-logic";
import { Button } from "../ui/button";
import { DisclosureChevron } from "../ui/DisclosureChevron";
import { DisclosureRegion } from "../ui/DisclosureRegion";
import { LiveStatusSpinner } from "../ui/spinner";
import type { ComposerSubagentStripItem } from "./ComposerSubagentStrip.logic";
import { formatContextMonitorTokens } from "./ContextMonitor.logic";
import { ContextWindowMeter } from "./ContextWindowMeter";
import {
  collectLiveSubagentRunItems,
  deriveSubagentRunCard,
  describeSubagentRunHeader,
  describeSubagentRunRow,
  isLaunchTurnLive,
  liveSubagentRunRows,
  type SubagentRunAction,
  type SubagentRunRow,
} from "./SubagentRunCard.logic";
import { useSubagentRunContext, type SubagentRunContextValue } from "./subagentRunContext";

const EMPTY_THREADS: SubagentRunContextValue["threads"] = [];
const EMPTY_IDS: ReadonlySet<string> = new Set();
const EMPTY_TASK_ENDS: SubagentRunContextValue["taskEndByToolUseId"] = new Map();

/** Name, role, and model of one subagent: the identity line every row shares. */
export function SubagentIdentityLine({ item }: { item: ComposerSubagentStripItem }) {
  // Without room for everything, the name stays whole and the rest gives way.
  return (
    <span className="flex max-w-full min-w-0 items-baseline gap-1.5" title={item.fullLabel}>
      <span className="min-w-0 truncate font-medium text-foreground/88">{item.primaryLabel}</span>
      {item.role || item.modelLabel || item.isBackground ? (
        <span className="min-w-0 shrink-[999] truncate text-ui-sm text-muted-foreground/48">
          {item.role ? <span className="text-muted-foreground/60">{item.role}</span> : null}
          {item.modelLabel ? (
            <span className={cn(item.role && "ml-1.5")}>{item.modelLabel}</span>
          ) : null}
          {item.isBackground ? (
            <span className={cn((item.role || item.modelLabel) && "ml-1.5")}>background</span>
          ) : null}
        </span>
      ) : null}
    </span>
  );
}

// Backticked spans in a one-line preview render as inline code, like the
// subagent's own reply does.
function renderInlineCode(text: string): ReactNode {
  const parts = text.split("`");
  if (parts.length < 3) return text;
  return parts.map((part, index) =>
    index % 2 === 1 && index < parts.length - 1 ? (
      <code key={index}>{part}</code>
    ) : (
      <Fragment key={index}>{part}</Fragment>
    ),
  );
}

function ActionText({ action }: { action: SubagentRunAction }) {
  return action.command ? (
    <code className="min-w-0 truncate">{action.command}</code>
  ) : (
    <span className="min-w-0 truncate">{action.label}</span>
  );
}

/** How many live subagents a folded card follows. */
const FOLDED_LIVE_LINES = 3;

/** What a live subagent does right now: its tool, its thinking, or what it writes. */
function SubagentNowLine({ row, named }: { row: SubagentRunRow; named?: boolean }) {
  return (
    <span
      data-testid="subagent-now"
      className="chat-markdown flex min-w-0 items-center gap-1.5 text-ui-sm text-muted-foreground/70"
    >
      {named ? (
        <>
          <span className="max-w-[40%] shrink-0 truncate">{row.item.primaryLabel}</span>
          <Separator />
        </>
      ) : null}
      {row.now ? (
        <ActionText action={row.now} />
      ) : (
        <span className="truncate">
          {describeSubagentRunRow(row, { nowMs: 0, allStopped: false }).word}
        </span>
      )}
    </span>
  );
}

function Separator() {
  return <span className="shrink-0 text-muted-foreground/40">·</span>;
}

function SubagentRunRowView({
  row,
  nowMs,
  allStopped,
  depth,
  context,
}: {
  row: SubagentRunRow;
  nowMs: number;
  allStopped: boolean;
  depth: number;
  context: SubagentRunContextValue | null;
}) {
  const [nestedOpen, setNestedOpen] = useState(false);
  const description = describeSubagentRunRow(row, { nowMs, allStopped });
  const live = row.phase === "running" || row.phase === "waiting" || row.phase === "starting";
  const { threadId } = row;
  const openThread = threadId && context ? () => context.onOpenThread(threadId) : undefined;
  const onStop = context?.onStop;
  const onBackground = context?.onBackground;
  const childThread = threadId
    ? context?.threads.find((candidate) => candidate.id === threadId)
    : undefined;
  const childContextUsage = childThread
    ? deriveLatestContextWindowState(childThread.activities).snapshot
    : null;
  const childContextLabel = childContextUsage
    ? childContextUsage.usedPercentage !== null
      ? `${Math.round(childContextUsage.usedPercentage)}%`
      : formatContextMonitorTokens(childContextUsage.usedTokens)
    : null;
  const nestedLabel = `launched ${row.nested.length} ${pluralize(row.nested.length, "subagent")}`;
  // One color in the row: the live spinner. Outcomes stay muted except failures.
  const wordToneClassName =
    description.statusKind === "failed"
      ? subagentStatusTextToneClassName("failed")
      : "text-muted-foreground/70";

  return (
    <div data-testid="subagent-run-row" data-phase={row.phase} data-depth={depth}>
      <div className="group/subagent-row relative flex min-w-0 items-center gap-1 rounded-lg px-1.5 py-0.5 transition-colors hover:bg-[var(--color-background-button-secondary-hover)] focus-within:bg-[var(--color-background-button-secondary-hover)] [&>button:not(:first-child)]:relative [&>button:not(:first-child)]:z-[1]">
        {/* The open button stretches over the whole row (chevron included);
            the row's own controls sit above it. */}
        <button
          type="button"
          className="flex min-w-0 flex-1 items-center gap-2 text-left outline-none after:absolute after:inset-0 after:rounded-lg after:content-[''] focus-visible:after:ring-1 focus-visible:after:ring-ring/60 disabled:cursor-default"
          disabled={!openThread}
          onClick={openThread}
          aria-label={`Open ${row.item.primaryLabel}`}
        >
          <span className="flex min-w-0 flex-1 flex-col overflow-hidden">
            {/* Name and state share a line only where both fit; the state wraps below
                otherwise. What a detail says is cut short before it wraps. */}
            <span className="flex min-w-0 flex-wrap items-center gap-x-2">
              <SubagentIdentityLine item={row.item} />
              <span
                className={cn(
                  "chat-markdown flex max-w-full min-w-0 items-center gap-1.5 text-ui-sm text-muted-foreground/70",
                  description.detail && "flex-[1_1_16rem]",
                )}
              >
                {live || row.phase === "starting" ? (
                  <LiveStatusSpinner
                    className={cn("size-3 shrink-0", subagentStatusTextToneClassName("running"))}
                  />
                ) : row.phase === "done" ? (
                  <CheckIcon className={cn("size-3 shrink-0", wordToneClassName)} />
                ) : null}
                <span className={cn("shrink-0", wordToneClassName)}>{description.word}</span>
                {description.durationLabel ? (
                  <>
                    <Separator />
                    <span className="shrink-0 tabular-nums">{description.durationLabel}</span>
                  </>
                ) : null}
                {description.detail?.kind === "outcome" ? (
                  <span className="min-w-0 truncate">
                    <span aria-hidden="true">→ </span>
                    {renderInlineCode(description.detail.text)}
                  </span>
                ) : null}
                {description.detail?.kind === "was-running" ? (
                  <span className="flex min-w-0 items-center gap-1.5">
                    <span className="shrink-0">→ was running</span>
                    <ActionText action={description.detail.action} />
                  </span>
                ) : null}
              </span>
            </span>
            {row.phase === "running" && row.now ? <SubagentNowLine row={row} /> : null}
          </span>
        </button>
        {childContextUsage ? (
          <ContextWindowMeter
            usage={childContextUsage}
            inlineLabel={childContextLabel}
            triggerClassName="relative z-[1]"
            popupSide="bottom"
          />
        ) : null}
        {row.nested.length > 0 ? (
          <Button
            type="button"
            variant="ghost"
            size="xs"
            className="shrink-0 text-muted-foreground/70"
            aria-expanded={nestedOpen}
            aria-label={nestedLabel}
            title={nestedLabel}
            onClick={() => setNestedOpen((open) => !open)}
          >
            <span className="@max-2xl:hidden">{nestedLabel}</span>
            <span className="@2xl:hidden">+{row.nested.length}</span>
            <DisclosureChevron open={nestedOpen} className="size-3" />
          </Button>
        ) : null}
        {live && openThread ? (
          // Message reveals on hover or keyboard focus; it stays in the tab order. A narrow
          // card has no room to reserve for it, and its row opens the same thread.
          <Button
            type="button"
            variant="ghost"
            size="xs"
            className="shrink-0 @max-2xl:hidden opacity-0 transition-opacity group-hover/subagent-row:opacity-100 group-focus-within/subagent-row:opacity-100 focus-visible:opacity-100"
            onClick={openThread}
          >
            <ChatBubbleIcon className="size-3" />
            Message
          </Button>
        ) : null}
        {live && depth === 0 && !row.item.isBackground && onBackground ? (
          <Button
            type="button"
            variant="ghost"
            size="icon-xs"
            className="shrink-0 opacity-0 transition-opacity group-hover/subagent-row:opacity-100 group-focus-within/subagent-row:opacity-100 focus-visible:opacity-100 pointer-coarse:opacity-100"
            onClick={() => void onBackground(row.item)}
            aria-label="Run in background (ctrl+b)"
            title="Run in background (ctrl+b)"
          >
            <BackgroundTrayIcon className="size-3" />
          </Button>
        ) : null}
        {live && onStop ? (
          <Button
            type="button"
            variant="ghost"
            size="xs"
            className="shrink-0"
            onClick={() => void onStop(row.item)}
            aria-label={`Stop ${row.item.primaryLabel}`}
          >
            <StopIcon className="size-2.5" />
            Stop
          </Button>
        ) : null}
        <ChevronRightIcon
          aria-hidden="true"
          className={cn(
            "size-3.5 shrink-0 @max-md:hidden text-muted-foreground/45 opacity-0 transition-opacity group-hover/subagent-row:opacity-100 group-focus-within/subagent-row:opacity-100",
            !openThread && "invisible",
          )}
        />
      </div>
      {row.nested.length > 0 ? (
        <DisclosureRegion open={nestedOpen}>
          <div className="ml-[0.6rem] border-l border-[color:var(--color-border-light)] pl-2">
            {row.nested.map((nestedRow) => (
              <SubagentRunRowView
                key={nestedRow.key}
                row={nestedRow}
                nowMs={nowMs}
                allStopped={allStopped}
                depth={depth + 1}
                context={context}
              />
            ))}
          </div>
        </DisclosureRegion>
      ) : null}
    </div>
  );
}

function collectThreadIds(rows: ReadonlyArray<SubagentRunRow>): string[] {
  return rows.flatMap((row) => [
    ...(row.threadId ? [row.threadId as string] : []),
    ...collectThreadIds(row.nested),
  ]);
}

export function SubagentRunCard({ workEntry }: { workEntry: WorkLogEntry }) {
  const context = useSubagentRunContext();
  const threads = context?.threads ?? EMPTY_THREADS;
  const parentThreadId = context?.parentThreadId ?? null;
  const backgrounded = context?.backgroundedProviderThreadIds ?? EMPTY_IDS;
  const launchTurnLive = context ? isLaunchTurnLive(workEntry, context.liveTurnId) : true;
  const taskEnds = context?.taskEndByToolUseId ?? EMPTY_TASK_ENDS;
  const runtimeRetired = context?.runtimeRetired === true;
  const card = useMemo(
    () =>
      deriveSubagentRunCard({
        subagents: workEntry.subagents ?? [],
        run: workEntry.subagentRun ?? { members: [] },
        threads,
        parentThreadId,
        backgroundedProviderThreadIds: backgrounded,
        launchTurnLive,
        taskEndByToolUseId: taskEnds,
        runtimeRetired,
      }),
    [
      backgrounded,
      launchTurnLive,
      parentThreadId,
      runtimeRetired,
      taskEnds,
      threads,
      workEntry.subagentRun,
      workEntry.subagents,
    ],
  );
  // Elapsed clocks tick locally so the transcript does not re-render each second.
  const nowMs = useNowMs(card.isLive);
  const [expanded, setExpandedChoice] = useState(false);
  const header = describeSubagentRunHeader(card, nowMs);
  const liveItems = collectLiveSubagentRunItems(card.rows);
  const onStop = context?.onStop;

  // Finished rows read their result from the child thread, which may not be
  // loaded yet; hold its detail while the card is open.
  // A folded live card follows only the subagents it names.
  const followedRows = expanded ? [] : liveSubagentRunRows(card.rows).slice(0, FOLDED_LIVE_LINES);
  const threadIdsKey = (
    expanded
      ? collectThreadIds(card.rows)
      : followedRows.flatMap((row) => (row.threadId ? [row.threadId as string] : []))
  )
    .toSorted()
    .join("\n");
  useEffect(() => {
    if (!threadIdsKey) return;
    const releases = threadIdsKey
      .split("\n")
      .map((threadId) => retainThreadDetailSubscription(ThreadId.makeUnsafe(threadId)));
    return () => {
      for (const release of releases) release();
    };
  }, [threadIdsKey]);

  // Report whether the card is on screen so the floating "N running" chip only
  // shows while it is not.
  const rootRef = useRef<HTMLDivElement | null>(null);
  const visibility = context?.visibility ?? null;
  const entryId = workEntry.id;
  const visibilityIdsKey = (workEntry.subagentRun?.entryIds ?? [entryId]).join("\n");
  useEffect(() => {
    const element = rootRef.current;
    if (!element || !visibility || typeof IntersectionObserver === "undefined") return;
    const observer = new IntersectionObserver(
      (observed) => {
        const last = observed.at(-1);
        if (!last) return;
        const viewportTop = last.rootBounds?.top ?? 0;
        for (const id of visibilityIdsKey.split("\n"))
          visibility.set(
            id,
            last.isIntersecting
              ? "visible"
              : last.boundingClientRect.bottom <= viewportTop
                ? "above"
                : "below",
          );
      },
      { root: element.closest('[data-chat-scroll-container="true"]') },
    );
    observer.observe(element);
    return () => {
      observer.disconnect();
      for (const id of visibilityIdsKey.split("\n")) visibility.set(id, null);
    };
  }, [visibilityIdsKey, visibility]);

  const HeaderIcon = card.isLive
    ? null
    : card.counts.failed > 0
      ? CircleAlertIcon
      : card.allStopped || (card.counts.interrupted > 0 && card.counts.done === 0)
        ? null
        : CircleCheckIcon;

  return (
    <div
      ref={rootRef}
      data-testid="subagent-run-card"
      data-subagent-run-card={entryId}
      data-expanded={expanded || undefined}
      className="@container my-0.5 text-ui"
    >
      <div className="flex min-w-0 items-center gap-1 py-0.5">
        <button
          type="button"
          className="flex min-w-0 flex-1 items-center gap-2 text-left"
          aria-expanded={expanded}
          onClick={() => setExpandedChoice(!expanded)}
        >
          {card.isLive ? (
            <LiveStatusSpinner
              className={cn("size-3.5 shrink-0", subagentStatusTextToneClassName("running"))}
            />
          ) : HeaderIcon ? (
            <HeaderIcon className={cn("size-3.5 shrink-0", "text-muted-foreground")} />
          ) : (
            <span aria-hidden="true" className="flex size-3.5 shrink-0 items-center justify-center">
              <span className="size-2 rounded-[2px] bg-muted-foreground/70" />
            </span>
          )}
          <span className="flex min-w-0 flex-wrap items-center gap-x-1.5">
            <span className="font-medium text-foreground/88">{header.title}</span>
            {header.nestedLabel ? (
              <span className="rounded-md bg-[var(--color-background-button-secondary)] px-1.5 text-ui-sm text-muted-foreground/75">
                {header.nestedLabel}
              </span>
            ) : null}
            {header.segments.map((segment) => (
              <Fragment key={segment.text}>
                <Separator />
                <span
                  className={cn(
                    "text-muted-foreground/75",
                    segment.tone === "failed" && subagentStatusTextToneClassName("failed"),
                  )}
                >
                  {segment.text}
                </span>
              </Fragment>
            ))}
            {header.durationLabel ? (
              <>
                <Separator />
                <span className="tabular-nums text-muted-foreground/75">
                  {header.durationLabel}
                </span>
              </>
            ) : null}
          </span>
          <DisclosureChevron open={expanded} className="text-muted-foreground/55" />
        </button>
        {card.isLive && liveItems.length > 0 && onStop ? (
          <Button
            type="button"
            variant="ghost"
            size="xs"
            className="shrink-0"
            onClick={() => void Promise.all(liveItems.map((item) => onStop(item)))}
          >
            <StopIcon className="size-2.5" />
            Stop all
          </Button>
        ) : null}
      </div>
      {followedRows.length > 0 ? (
        <div className="ml-[1.375rem] flex min-w-0 flex-col pb-0.5">
          {followedRows.map((row) => (
            <SubagentNowLine key={row.key} row={row} named={card.counts.running > 1} />
          ))}
        </div>
      ) : null}
      <DisclosureRegion open={expanded}>
        {/* Rows hang under the header's label, unboxed, like an expanded tool group. */}
        <div className="ml-4 pb-0.5">
          {card.rows.map((row) => (
            <SubagentRunRowView
              key={row.key}
              row={row}
              nowMs={nowMs}
              allStopped={card.allStopped}
              depth={0}
              context={context}
            />
          ))}
        </div>
      </DisclosureRegion>
    </div>
  );
}
