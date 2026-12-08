import type { AutomationRun } from "@saint/contracts";
import { useEffect, useState } from "react";

import { Button } from "~/components/ui/button";
import { DisclosureRegion } from "~/components/ui/DisclosureRegion";
import { CentralIcon } from "~/lib/central-icons";
import { cn } from "~/lib/utils";
import {
  canCancelAutomationRun,
  formatRelativeTime,
  formatRunTimestamp,
  isRowInteractiveEventTarget,
  isTriageRun,
  RunStatusIndicator,
  runResultSummary,
  runResultTitle,
  runStatusLabel,
} from "./automationRunDisplay";

export function AutomationRunRow({
  run,
  threadAvailable,
  defaultExpanded = false,
  onOpen,
  onCancel,
  onMarkRead,
  onArchive,
}: {
  readonly run: AutomationRun;
  /** True only when `run.threadId` points to an existing thread in the store. */
  readonly threadAvailable: boolean;
  readonly defaultExpanded?: boolean;
  readonly onOpen: (threadId: NonNullable<AutomationRun["threadId"]>) => void;
  readonly onCancel: () => void;
  readonly onMarkRead: (unread: boolean) => void;
  readonly onArchive: (archived: boolean) => void;
}) {
  const active = canCancelAutomationRun(run);
  const archived = run.result?.archivedAt !== null && run.result?.archivedAt !== undefined;
  const triageActionable = run.result !== null || isTriageRun(run);
  const unread = run.result ? run.result.unread : triageActionable;
  const openable = threadAvailable && run.threadId != null;
  const resultTitle = runResultTitle(run);
  const summary = runResultSummary(run);
  const detailMessage = run.error?.trim() || summary;
  const expandable = !openable;
  const [expanded, setExpanded] = useState(defaultExpanded);

  useEffect(() => {
    if (defaultExpanded) {
      setExpanded(true);
    }
  }, [defaultExpanded]);

  const handleRowActivate = () => {
    if (openable && run.threadId) {
      onOpen(run.threadId as NonNullable<AutomationRun["threadId"]>);
      return;
    }
    if (expandable) {
      setExpanded((current) => !current);
    }
  };

  return (
    <div className="flex flex-col">
      {/* Opens the run's thread when available, or expands its inline error/details when no
          thread exists so clicking a failed run never bounces to Home. */}
      <div
        role="button"
        tabIndex={0}
        aria-expanded={expandable ? expanded : undefined}
        onClick={handleRowActivate}
        onKeyDown={(event) => {
          if (isRowInteractiveEventTarget(event.target, event.currentTarget)) {
            return;
          }
          if (event.key === "Enter" || event.key === " ") {
            event.preventDefault();
            handleRowActivate();
          }
        }}
        className="group flex cursor-pointer items-center gap-2 rounded-md px-1.5 py-1.5 text-ui leading-snug transition-colors hover:bg-foreground/[0.03]"
      >
        <RunStatusIndicator status={run.status} />
        <div className="min-w-0 flex-1 truncate" title={detailMessage}>
          <span className="text-foreground/90">{runStatusLabel(run.status)}</span>
          {resultTitle ? <span className="text-foreground/90"> · {resultTitle}</span> : null}
          <span className="text-muted-foreground"> · {summary}</span>
        </div>
        {triageActionable ? (
          <div className="flex shrink-0 items-center gap-1.5 opacity-0 transition-opacity focus-within:opacity-100 group-hover:opacity-100">
            <button
              type="button"
              onClick={(event) => {
                event.stopPropagation();
                onMarkRead(!unread);
              }}
              className="text-muted-foreground transition-colors hover:text-foreground"
            >
              {unread ? "Read" : "Unread"}
            </button>
            <button
              type="button"
              onClick={(event) => {
                event.stopPropagation();
                onArchive(!archived);
              }}
              title={
                run.permissionSnapshot.worktreeMode === "local"
                  ? undefined
                  : "Archiving does not remove generated worktrees or branches."
              }
              className="text-muted-foreground transition-colors hover:text-foreground"
            >
              {archived ? "Unarchive" : "Archive"}
            </button>
          </div>
        ) : null}
        {active ? (
          <Button
            type="button"
            size="icon-chip"
            variant="ghost"
            aria-label="Cancel run"
            onClick={(event) => {
              event.stopPropagation();
              onCancel();
            }}
          >
            <CentralIcon name="stop" className="size-3.5" />
          </Button>
        ) : null}
        <span className="shrink-0 tabular-nums text-muted-foreground">
          {formatRelativeTime(run.finishedAt ?? run.startedAt ?? run.scheduledFor)}
        </span>
        {expandable ? (
          <CentralIcon
            name="chevron-down-small"
            className={cn(
              "size-3 shrink-0 text-muted-foreground/70 transition-transform",
              expanded && "rotate-180",
            )}
          />
        ) : null}
      </div>
      {expandable ? (
        <DisclosureRegion open={expanded}>
          <div
            className={cn(
              "mt-1 mb-1 ml-6 flex flex-col gap-1 rounded-md border px-2.5 py-2 text-ui-sm leading-snug",
              run.status === "failed"
                ? "border-destructive/30 bg-destructive/5 text-foreground"
                : "border-border bg-foreground/[0.03] text-muted-foreground",
            )}
          >
            <p className="select-text whitespace-pre-wrap break-words">{detailMessage}</p>
            <p className="text-ui-xs text-muted-foreground">
              {formatRunTimestamp(run.finishedAt ?? run.startedAt ?? run.scheduledFor)} ·{" "}
              {run.threadId === null
                ? "No thread was created for this run."
                : "This run's thread is no longer available."}
            </p>
          </div>
        </DisclosureRegion>
      ) : null}
    </div>
  );
}
