import type { ProviderKind, ThreadId } from "@saint/contracts";
import { useState } from "react";
import { useHostId } from "~/hosts/hostScope";
import { useThreadContextInspection } from "~/hooks/useThreadContextInspection";
import { type ContextWindowSnapshot, deriveContextWindowMeterDisplay } from "~/lib/contextWindow";
import { cn } from "~/lib/utils";
import { Popover, PopoverPopup, PopoverTrigger } from "../ui/popover";
import {
  ContextMonitor,
  type ContextMonitorAutoCompactControl,
  type ContextMonitorCompactAction,
} from "./ContextMonitor";
import type { NestedSessionContextSummary } from "./ContextMonitor.logic";

function LiveInspectedContextMonitor(props: {
  readonly threadId: ThreadId;
  readonly provider: ProviderKind;
  readonly isServerThread: boolean;
  readonly open: boolean;
  readonly usage: ContextWindowSnapshot;
  readonly cumulativeCostUsd?: number | null;
  readonly activeWindowLabel?: string | null;
  readonly pendingWindowLabel?: string | null;
  readonly showClaudeCache?: boolean;
  readonly autoCompactControl?: ContextMonitorAutoCompactControl | null;
  readonly compactAction?: ContextMonitorCompactAction;
  readonly nestedSessions?: ReadonlyArray<NestedSessionContextSummary>;
  readonly onOpenNestedSession?: (threadId: ThreadId) => void;
}) {
  const hostId = useHostId();
  const inspection = useThreadContextInspection({
    threadId: props.threadId,
    hostId,
    provider: props.provider,
    enabled: props.open,
    isServerThread: props.isServerThread,
    usageRevision: props.usage.updatedAt,
  });

  return (
    <ContextMonitor
      usage={props.usage}
      provider={props.provider}
      liveInspection={inspection.data ?? null}
      isLoadingLiveInspection={inspection.isFetching}
      onRefreshLiveInspection={() => {
        void inspection.refetch();
      }}
      {...(props.cumulativeCostUsd !== undefined
        ? { cumulativeCostUsd: props.cumulativeCostUsd }
        : {})}
      {...(props.activeWindowLabel !== undefined
        ? { activeWindowLabel: props.activeWindowLabel }
        : {})}
      {...(props.pendingWindowLabel !== undefined
        ? { pendingWindowLabel: props.pendingWindowLabel }
        : {})}
      {...(props.showClaudeCache !== undefined ? { showClaudeCache: props.showClaudeCache } : {})}
      {...(props.autoCompactControl !== undefined
        ? { autoCompactControl: props.autoCompactControl }
        : {})}
      {...(props.compactAction ? { compactAction: props.compactAction } : {})}
      {...(props.nestedSessions ? { nestedSessions: props.nestedSessions } : {})}
      {...(props.onOpenNestedSession ? { onOpenNestedSession: props.onOpenNestedSession } : {})}
    />
  );
}

export function ContextWindowMeter(props: {
  usage: ContextWindowSnapshot;
  threadId?: ThreadId | null | undefined;
  provider?: ProviderKind | null | undefined;
  isServerThread?: boolean | undefined;
  cumulativeCostUsd?: number | null | undefined;
  activeWindowLabel?: string | null | undefined;
  pendingWindowLabel?: string | null | undefined;
  showClaudeCache?: boolean;
  autoCompactControl?: ContextMonitorAutoCompactControl | null | undefined;
  nestedSessions?: ReadonlyArray<NestedSessionContextSummary> | undefined;
  onOpenNestedSession?: ((threadId: ThreadId) => void) | undefined;
  /** Optional inline percentage/token badge rendered beside the ring trigger (used on nested session rows). */
  inlineLabel?: string | null | undefined;
  triggerClassName?: string | undefined;
  /** Where the details open; above the ring unless something there must stay readable. */
  popupSide?: "top" | "bottom";
  onOpenChange?: (open: boolean) => void;
  compactAction?: ContextMonitorCompactAction;
}) {
  const { usage, cumulativeCostUsd, activeWindowLabel, pendingWindowLabel } = props;
  const [open, setOpen] = useState(false);
  const display = deriveContextWindowMeterDisplay(usage);
  const radius = 6;
  const circumference = 2 * Math.PI * radius;
  // Keep a small visible arc whenever non-zero context is used (e.g. 1-3% of a 1M window)
  // while leaving 0% as an empty track with no stray round-cap dot.
  const visualPercentage =
    display.normalizedPercentage > 0 ? Math.max(display.normalizedPercentage, 5) : 0;
  const dashOffset = circumference - (visualPercentage / 100) * circumference;

  const canInspectLive =
    props.threadId != null && props.provider === "claudeAgent" && props.isServerThread !== false;

  return (
    <Popover
      open={open}
      onOpenChange={(nextOpen) => {
        setOpen(nextOpen);
        props.onOpenChange?.(nextOpen);
      }}
    >
      <PopoverTrigger
        openOnHover
        delay={150}
        closeDelay={0}
        render={
          <button
            type="button"
            className={cn(
              "group inline-flex shrink-0 items-center justify-center gap-1 rounded-full p-0.5 transition-opacity hover:opacity-80",
              props.inlineLabel &&
                "rounded-md px-1 py-0.5 text-ui-xs tabular-nums text-muted-foreground hover:bg-muted/50 hover:text-foreground",
              props.triggerClassName,
            )}
            aria-label={display.ariaLabel}
            onClick={(event) => {
              event.stopPropagation();
            }}
          >
            <span className="relative flex h-4 w-4 shrink-0 items-center justify-center">
              <svg
                viewBox="0 0 16 16"
                className="-rotate-90 absolute inset-0 h-full w-full transform-gpu"
                aria-hidden="true"
              >
                <circle
                  cx="8"
                  cy="8"
                  r={radius}
                  fill="none"
                  stroke="currentColor"
                  strokeWidth="2"
                  className="text-muted-foreground/25 dark:text-muted-foreground/40"
                />
                {visualPercentage > 0 ? (
                  <circle
                    cx="8"
                    cy="8"
                    r={radius}
                    fill="none"
                    stroke="currentColor"
                    strokeWidth="2"
                    strokeLinecap="round"
                    strokeDasharray={circumference}
                    strokeDashoffset={dashOffset}
                    className="text-primary transition-[stroke-dashoffset] duration-500 ease-out motion-reduce:transition-none dark:text-[var(--color-text-foreground)]"
                  />
                ) : null}
              </svg>
            </span>
            {props.inlineLabel ? <span>{props.inlineLabel}</span> : null}
          </button>
        }
      />
      <PopoverPopup
        tooltipStyle
        side={props.popupSide ?? "top"}
        align="end"
        className="w-72 max-w-[min(20rem,calc(100vw-2rem))] px-3 py-2.5"
      >
        {canInspectLive && props.threadId && props.provider ? (
          <LiveInspectedContextMonitor
            threadId={props.threadId}
            provider={props.provider}
            isServerThread={props.isServerThread !== false}
            open={open}
            usage={usage}
            {...(cumulativeCostUsd !== undefined ? { cumulativeCostUsd } : {})}
            {...(activeWindowLabel !== undefined ? { activeWindowLabel } : {})}
            {...(pendingWindowLabel !== undefined ? { pendingWindowLabel } : {})}
            {...(props.showClaudeCache !== undefined
              ? { showClaudeCache: props.showClaudeCache }
              : {})}
            {...(props.autoCompactControl !== undefined
              ? { autoCompactControl: props.autoCompactControl }
              : {})}
            {...(props.compactAction ? { compactAction: props.compactAction } : {})}
            {...(props.nestedSessions ? { nestedSessions: props.nestedSessions } : {})}
            {...(props.onOpenNestedSession
              ? { onOpenNestedSession: props.onOpenNestedSession }
              : {})}
          />
        ) : (
          <ContextMonitor
            usage={usage}
            {...(props.provider !== undefined ? { provider: props.provider } : {})}
            {...(cumulativeCostUsd !== undefined ? { cumulativeCostUsd } : {})}
            {...(activeWindowLabel !== undefined ? { activeWindowLabel } : {})}
            {...(pendingWindowLabel !== undefined ? { pendingWindowLabel } : {})}
            {...(props.showClaudeCache !== undefined
              ? { showClaudeCache: props.showClaudeCache }
              : {})}
            {...(props.autoCompactControl !== undefined
              ? { autoCompactControl: props.autoCompactControl }
              : {})}
            {...(props.compactAction ? { compactAction: props.compactAction } : {})}
            {...(props.nestedSessions ? { nestedSessions: props.nestedSessions } : {})}
            {...(props.onOpenNestedSession
              ? { onOpenNestedSession: props.onOpenNestedSession }
              : {})}
          />
        )}
      </PopoverPopup>
    </Popover>
  );
}
