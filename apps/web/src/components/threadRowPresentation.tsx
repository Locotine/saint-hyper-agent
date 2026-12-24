// FILE: threadRowPresentation.tsx
// Purpose: What a sidebar thread row shows besides its title: meta chips (automation, handoff,
//          fork, worktree), the pull request chip, the terminal status and the hover card.
//          Shared by this computer's rows and a remote host's rows so both read the same.
// Layer: Sidebar UI
// Exports: resolveThreadRowMetaChips, resolveThreadRowPrChip, terminalStatusFromThreadState,
//          SidebarThreadHoverCardPopup

import type { AutomationDefinition } from "@saint/contracts";
import type { MouseEvent, ReactNode } from "react";

import type { AppSettings } from "~/appSettings";
import {
  PR_STATE_PRESENTATION_ICONS,
  resolvePrStatePresentation,
} from "~/components/pullRequest/pullRequestStatePresentation";
import { modelQueryOptionsForProviderInstance } from "~/hooks/useProviderModelCatalog";
import type { ThreadPullRequest } from "~/hooks/useThreadPullRequests";
import { useHostId } from "~/hosts/hostScope";
import { ClockIcon, GitBranchIcon, WorktreeIcon } from "~/lib/icons";
import { resolveProviderDiscoveryCwd } from "~/lib/providerDiscovery";
import { formatRelativeTime } from "~/lib/relativeTime";
import { resolveThreadEnvironmentPresentation } from "~/lib/threadEnvironment";
import { resolveThreadHandoffBadgeLabel } from "~/lib/threadHandoff";
import { cn } from "~/lib/utils";
import { formatCadence } from "~/routes/-automations.shared";
import type { Project, SidebarThreadSummary, Thread } from "~/types";
import {
  resolveThreadHoverCardMetadata,
  resolveThreadStatusTrailingIndicator,
  type ThreadStatusPill,
} from "./Sidebar.logic";
import { SidebarGlyph, sidebarGlyphClass } from "./sidebarGlyphs";
import { createThreadHoverCardAnchor } from "./sidebarHoverCardAnchors";
import {
  SIDEBAR_HOVER_CARD_POPUP_PROPS,
  SIDEBAR_HOVER_CARD_SURFACE_CLASS_NAME,
} from "./sidebarHoverCardStyles";
import type { SidebarThreadTerminalStatus } from "./SidebarThreadRowContent";
import { ThreadHoverCardContent } from "./ThreadHoverCardContent";
import { TooltipPopup } from "./ui/tooltip";

function WorktreeBadgeGlyph({ className }: { className?: string }) {
  return <WorktreeIcon aria-hidden="true" className={sidebarGlyphClass("meta", className)} />;
}

function resolveWorktreeBadgeLabel(
  thread: Pick<Thread, "envMode" | "worktreePath">,
): string | null {
  return resolveThreadEnvironmentPresentation({
    envMode: thread.envMode,
    worktreePath: thread.worktreePath,
  }).worktreeBadgeLabel;
}

type ThreadMetaChip = {
  id: "automation" | "handoff" | "fork" | "worktree" | "pr";
  tooltip: string;
  icon: ReactNode;
};

/**
 * Back-to-front order: first = behind, last = in front.
 * Priority lowest -> highest: handoff -> fork -> worktree.
 */
export function resolveThreadRowMetaChips(input: {
  thread: Pick<Thread, "forkSourceThreadId" | "envMode" | "worktreePath" | "handoff">;
  includeHandoffBadge: boolean;
  /**
   * When the leading provider avatar already renders the source → target handoff
   * pair, the trailing handoff chip is a redundant double icon and is dropped.
   */
  handoffShownInAvatar?: boolean;
  /** Heartbeat automations targeting this thread; surfaced as an at-a-glance clock chip. */
  threadAutomations?: readonly AutomationDefinition[] | undefined;
}): ThreadMetaChip[] {
  const chips: ThreadMetaChip[] = [];
  const threadAutomations = input.threadAutomations;
  if (threadAutomations && threadAutomations.length > 0) {
    const anyEnabled = threadAutomations.some((automation) => automation.enabled);
    const firstAutomation = threadAutomations[0]!;
    const tooltip =
      threadAutomations.length === 1
        ? `${firstAutomation.name} · ${
            firstAutomation.enabled ? formatCadence(firstAutomation.schedule) : "Paused"
          }`
        : `${threadAutomations.length} automations`;
    chips.push({
      id: "automation",
      tooltip,
      icon: (
        <SidebarGlyph
          icon={ClockIcon}
          variant="meta"
          className={anyEnabled ? "text-muted-foreground/55" : "text-muted-foreground/40"}
        />
      ),
    });
  }

  const handoffBadgeLabel = resolveThreadHandoffBadgeLabel(input.thread);
  if (input.includeHandoffBadge && !input.handoffShownInAvatar && handoffBadgeLabel) {
    chips.push({
      id: "handoff",
      tooltip: handoffBadgeLabel,
      icon: (
        <SidebarGlyph icon={GitBranchIcon} variant="meta" className="text-muted-foreground/55" />
      ),
    });
  }

  if (input.thread.forkSourceThreadId) {
    chips.push({
      id: "fork",
      tooltip: "Forked thread",
      icon: (
        <SidebarGlyph
          icon={GitBranchIcon}
          variant="meta"
          className="text-emerald-600 dark:text-emerald-300/90"
        />
      ),
    });
  }

  const worktreeBadgeLabel = resolveWorktreeBadgeLabel(input.thread);
  if (worktreeBadgeLabel) {
    chips.push({
      id: "worktree",
      tooltip: worktreeBadgeLabel,
      icon: <WorktreeBadgeGlyph className="text-muted-foreground/55" />,
    });
  }

  return chips;
}

// The thread's PR state, as a plain meta chip that closes the row (the hover card's PR
// row is the clickable way to open it).
export function resolveThreadRowPrChip(pr: NonNullable<ThreadPullRequest>): ThreadMetaChip {
  const presentation = resolvePrStatePresentation(pr);
  return {
    id: "pr",
    tooltip: `#${pr.number} ${presentation.label}: ${pr.title}`,
    icon: (
      <SidebarGlyph
        icon={PR_STATE_PRESENTATION_ICONS[presentation.iconKind]}
        variant="meta"
        className={presentation.colorClass}
      />
    ),
  };
}

export function terminalStatusFromThreadState(input: {
  runningTerminalIds: string[];
  terminalAttentionStatesById: Record<string, "attention" | "review">;
}): SidebarThreadTerminalStatus | null {
  const terminalAttentionStates = Object.values(input.terminalAttentionStatesById ?? {});
  if (terminalAttentionStates.includes("attention")) {
    return {
      label: "Terminal input needed",
      colorClass: "text-amber-600 dark:text-amber-300/90",
      pulse: false,
    };
  }
  if ((input.runningTerminalIds?.length ?? 0) > 0) {
    return {
      label: "Terminal process running",
      colorClass: "text-teal-600 dark:text-teal-300/90",
      pulse: true,
    };
  }
  if (terminalAttentionStates.includes("review")) {
    return {
      label: "Terminal task completed",
      colorClass: "text-emerald-600 dark:text-emerald-300/90",
      pulse: false,
    };
  }
  return null;
}

/** Shared rich hover card for thread rows, whichever computer the thread runs on. */
export function SidebarThreadHoverCardPopup({
  thread,
  hoverAnchorId,
  isActive,
  hoverProject,
  pr,
  threadStatus,
  appSettings,
  serverCwd,
  onOpenPullRequest,
}: {
  readonly thread: SidebarThreadSummary;
  readonly hoverAnchorId: string;
  readonly isActive: boolean;
  readonly hoverProject: Project | null;
  readonly pr: ThreadPullRequest;
  readonly threadStatus: ThreadStatusPill | null;
  readonly appSettings: AppSettings;
  readonly serverCwd: string | null;
  readonly onOpenPullRequest: (event: MouseEvent<HTMLElement>, prUrl: string) => void;
}) {
  const hostId = useHostId();
  const hoverMetadata = resolveThreadHoverCardMetadata({
    thread,
    project: hoverProject,
  });
  const hoverStatus = resolveThreadStatusTrailingIndicator({
    status: threadStatus,
    isActive,
  });
  return (
    <TooltipPopup
      {...SIDEBAR_HOVER_CARD_POPUP_PROPS}
      // Zero the viewport's px-2 py-1 inset so the card's own padding matches
      // the project PreviewCard (which has no viewport). The var also drives
      // the viewport width calc, so setting it to 0 keeps the content full-width.
      viewportClassName="[--viewport-inline-padding:0px] py-0"
      anchor={createThreadHoverCardAnchor(hoverAnchorId)}
      className={cn(SIDEBAR_HOVER_CARD_SURFACE_CLASS_NAME, "whitespace-normal leading-tight")}
    >
      <ThreadHoverCardContent
        threadId={thread.id}
        title={thread.title}
        timeLabel={formatRelativeTime(thread.updatedAt ?? thread.createdAt)}
        projectName={hoverMetadata.projectName}
        projectCwd={hoverMetadata.projectCwd}
        projectAppearance={hoverProject?.appearance ?? null}
        sourceProjectName={hoverMetadata.sourceProjectName}
        branch={hoverMetadata.branch}
        worktreeName={hoverMetadata.worktreeName}
        pullRequest={pr}
        onOpenPullRequest={onOpenPullRequest}
        model={thread.modelSelection}
        modelCatalogQueryOptions={modelQueryOptionsForProviderInstance({
          provider: thread.modelSelection.provider,
          instanceId: thread.modelSelection.instanceId ?? thread.modelSelection.provider,
          settings: appSettings,
          enabled: false,
          hostId,
          cwd: resolveProviderDiscoveryCwd({
            activeThreadWorktreePath: thread.worktreePath,
            activeProjectCwd: hoverProject?.cwd ?? null,
            serverCwd,
          }),
        })}
        status={hoverStatus}
      />
    </TooltipPopup>
  );
}
