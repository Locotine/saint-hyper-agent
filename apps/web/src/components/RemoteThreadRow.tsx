// FILE: RemoteThreadRow.tsx
// Purpose: A remote host's thread in the sidebar. It is drawn with the same row pieces as this
//          computer's threads (title, status glyph, hover pin/archive/delete, nested subagent
//          sessions) and opens the same right-click menu, acting on the host instead.
// Layer: Sidebar UI
// Exports: RemoteThreadRow, HostLabel, useRemotePinnedThreads, useRemoteSnoozedThreads

import type { ProjectId, ThreadId } from "@saint/contracts";
import { isGenericChatThreadTitle } from "@saint/shared/chatThreads";
import {
  LOCAL_HOST_ID,
  scopeThread,
  unscopeThread,
  type HostId,
  type ScopedThreadId,
} from "@saint/shared/hostId";
import { useContext, useMemo, useSyncExternalStore, type MouseEvent } from "react";

import { useAppSettings } from "~/appSettings";
import { toastManager } from "~/components/ui/toast";
import { useDismissedThreadStatusKeys } from "~/hooks/useDismissedThreadStatusKeys";
import { useHostAutomationsByThread } from "~/hooks/useHostAutomations";
import { useThreadPullRequests } from "~/hooks/useThreadPullRequests";
import { apiFor, HostScope } from "~/hosts/hostScope";
import { hostStores } from "~/hosts/hostStores";
import { ServerIcon } from "~/lib/icons";
import { threadState, type RemoteCatalogThread } from "~/lib/remoteHostCatalog";
import { resolveSubagentThreadStatusKind } from "~/lib/subagentPresentation";
import { showThreadSelectionMenu } from "~/lib/threadContextMenu";
import { beginThreadDrag, endThreadDrag } from "~/lib/threadDrag";
import { cn, isMacNavigatorPlatform } from "~/lib/utils";
import { usePinnedThreadsStore } from "~/pinnedThreadsStore";
import { useStore } from "~/store";
import { useThreadPrewarmIntent } from "~/threadPrewarmIntent";
import { selectThreadTerminalState, useTerminalStateStore } from "~/terminalStateStore";
import { useThreadSelectionStore } from "~/threadSelectionStore";
import type { SidebarThreadSummary } from "~/types";
import {
  createSidebarThreadHoverAnchorId,
  resolveThreadRowAriaLabel,
  resolveThreadRowClassName,
  sortThreadsForSidebar,
} from "./Sidebar.logic";
import {
  RemoteThreadJumpLabels,
  remoteThreadRowAttributes,
  useOpenHostThread,
  type RemoteThreadSection,
} from "./remoteThreadNavigation";
import { SIDEBAR_HOVER_CARD_TRIGGER_PROPS } from "./sidebarHoverCardStyles";
import { LazySidebarTooltip } from "./SidebarLazyHoverCard";
import {
  NestedThreadsToggle,
  SidebarNestedThreads,
  useNestedThreadsOpen,
} from "./SidebarNestedThreads";
import { SidebarRowHoverActions } from "./SidebarRowHoverActions";
import { SidebarThreadRowContent } from "./SidebarThreadRowContent";
import { useThreadRowDoubleTap } from "./sidebarThreadRowGestures";
import { ThreadArchiveActionButton } from "./ThreadArchiveActionButton";
import { ThreadDeleteActionButton } from "./ThreadDeleteActionButton";
import { ThreadPinToggleButton } from "./ThreadPinToggleButton";
import {
  resolveThreadRowMetaChips,
  resolveThreadRowPrChip,
  SidebarThreadHoverCardPopup,
  terminalStatusFromThreadState,
} from "./threadRowPresentation";
import { ThreadRowTrailingCluster } from "./ThreadRowTrailingCluster";
import { SidebarMenuSubButton, SidebarMenuSubItem } from "./ui/sidebar";
import { TooltipTrigger } from "./ui/tooltip";
import { resolveHostThreadStatus, useRemoteThreadMenu } from "./useRemoteThreadMenu";

export function HostLabel(props: { host: string }) {
  return (
    <span className="flex min-w-0 shrink items-center gap-1 text-ui-xs text-muted-foreground/79">
      <ServerIcon aria-hidden className="size-3 shrink-0" />
      <span className="truncate">{props.host}</span>
    </span>
  );
}

function useHostThreadSummary(hostId: HostId, threadId: string): SidebarThreadSummary | undefined {
  return useSyncExternalStore(
    hostStores.subscribe,
    () => hostStores.peek(hostId)?.getState().sidebarThreadSummaryById[threadId as ThreadId],
  );
}

/** The sidebar's selection holds bare ids for this computer and host-qualified ids for a host. */
const selectionId = (scopedId: ScopedThreadId) => scopedId as string as ThreadId;

function openPullRequestLink(event: MouseEvent<HTMLElement>, prUrl: string) {
  event.preventDefault();
  event.stopPropagation();
  void apiFor(LOCAL_HOST_ID)
    ?.shell.openExternal(prUrl)
    .catch((error: unknown) =>
      toastManager.add({
        type: "error",
        title: "Unable to open PR link",
        description: error instanceof Error ? error.message : "An error occurred.",
      }),
    );
}

type RowChildren = readonly RemoteCatalogThread[];

export function RemoteThreadRow(props: {
  hostId: HostId;
  host: string;
  thread: RemoteCatalogThread;
  activeThreadParam: string | null;
  /** Pinned rows sit flush left and name their host. */
  variant?: "standard" | "pinned";
  /** Where the row is listed, for the thread shortcuts; null leaves it out of them. */
  section?: RemoteThreadSection | null;
  /** The project's listed threads in order, for Shift+click range selection. */
  orderedThreadIds?: readonly ThreadId[];
}) {
  return (
    <HostScope hostId={props.hostId}>
      <RemoteThreadRowBody {...props} />
    </HostScope>
  );
}

function RemoteThreadRowBody(props: {
  hostId: HostId;
  host: string;
  thread: RemoteCatalogThread;
  activeThreadParam: string | null;
  variant?: "standard" | "pinned";
  section?: RemoteThreadSection | null;
  orderedThreadIds?: readonly ThreadId[];
}) {
  const { hostId, host, thread: entry, activeThreadParam, variant = "standard" } = props;
  const section = props.section === undefined ? "project" : props.section;
  const threadId = entry.id as ThreadId;
  const scopedId = scopeThread(hostId, threadId);
  const summary = useHostThreadSummary(hostId, entry.id);
  const openHostThread = useOpenHostThread();
  const threadPrewarm = useThreadPrewarmIntent();
  const threadJumpLabel = useContext(RemoteThreadJumpLabels).get(scopedId) ?? null;
  const threadAutomations = useHostAutomationsByThread(hostId)?.get(threadId);
  const { settings } = useAppSettings();
  const menu = useRemoteThreadMenu({ hostId, host });
  const onRenamePointerUp = useThreadRowDoubleTap(menu.rename);
  const nested = useNestedThreadsOpen(scopedId);
  const pinnedInStore = usePinnedThreadsStore((store) => store.pinnedThreadIds.includes(scopedId));
  const dismissedKeys = useDismissedThreadStatusKeys();
  const isSelected = useThreadSelectionStore((store) =>
    store.selectedThreadIds.has(selectionId(scopedId)),
  );
  const terminal = useTerminalStateStore((store) =>
    selectThreadTerminalState(store.terminalStateByThreadId, scopedId),
  );
  const project = useStore((store) =>
    store.projects.find((candidate) => candidate.id === summary?.projectId),
  );
  const prThreads = useMemo(() => (summary ? [summary] : []), [summary]);
  const prProjectCwds = useMemo(
    () => new Map(project ? [[project.id, project.cwd] as const] : []),
    [project],
  );
  const pr = useThreadPullRequests({ threads: prThreads, projectCwdById: prProjectCwds }).get(
    threadId,
  );
  if (!summary) return null;

  const isPinned = pinnedInStore || summary.isPinned === true;
  const isActive = scopedId === activeThreadParam;
  const status = resolveHostThreadStatus(hostId, summary, dismissedKeys);
  const terminalEntryPoint = terminal.entryPoint === "terminal";
  const prChip = !summary.forkSourceThreadId && pr ? resolveThreadRowPrChip(pr) : null;
  const hoverAnchorId = createSidebarThreadHoverAnchorId({
    scope: variant === "pinned" ? "pinned" : "project",
    threadId,
  });
  const open = () => openHostThread(scopedId);

  const onClick = (event: MouseEvent<HTMLElement>) => {
    const selection = useThreadSelectionStore.getState();
    if (isMacNavigatorPlatform() ? event.metaKey : event.ctrlKey) {
      event.preventDefault();
      selection.toggleThread(selectionId(scopedId));
      return;
    }
    if (event.shiftKey) {
      event.preventDefault();
      selection.rangeSelectTo(
        selectionId(scopedId),
        (props.orderedThreadIds ?? [threadId]).map((id) => selectionId(scopeThread(hostId, id))),
      );
      return;
    }
    selection.clearSelection();
    selection.setAnchor(selectionId(scopedId));
    open();
  };
  const onContextMenu = (event: MouseEvent<HTMLElement>) => {
    event.preventDefault();
    const position = { x: event.clientX, y: event.clientY };
    // A right-click inside an active multi-selection acts on the whole selection; anywhere
    // else it drops the selection and targets the row.
    if (isSelected && showThreadSelectionMenu(position)) return;
    useThreadSelectionStore.getState().clearSelection();
    void menu.openMenu(threadId, position);
  };

  const tone =
    isActive || isSelected
      ? "text-foreground/54 dark:text-foreground/64"
      : "text-muted-foreground/34";
  const pinned = variant === "pinned";
  const children: RowChildren = entry.children;
  return (
    <>
      <SidebarMenuSubItem
        data-thread-hover-anchor={hoverAnchorId}
        className="group/thread-row w-full"
        data-thread-item
        {...(section === null ? {} : remoteThreadRowAttributes(section, scopedId))}
      >
        <LazySidebarTooltip
          renderPopup={() => (
            <SidebarThreadHoverCardPopup
              thread={summary}
              hoverAnchorId={hoverAnchorId}
              isActive={isActive}
              hoverProject={project ?? null}
              pr={pr ?? null}
              threadStatus={status}
              appSettings={settings}
              serverCwd={null}
              onOpenPullRequest={openPullRequestLink}
            />
          )}
        >
          <TooltipTrigger
            {...SIDEBAR_HOVER_CARD_TRIGGER_PROPS}
            render={
              <SidebarMenuSubButton
                render={<div role="button" tabIndex={0} />}
                size="sm"
                isActive={isActive}
                aria-label={resolveThreadRowAriaLabel(summary)}
                aria-description={prChip?.tooltip}
                className={cn(
                  resolveThreadRowClassName({
                    isActive,
                    isSelected,
                    isSnoozeReminder: status?.label === "Reminder",
                  }),
                  pinned ? "pl-2" : null,
                  "pr-2",
                )}
                draggable
                onDragStart={(event) => beginThreadDrag(event, threadId, hostId)}
                onDragEnd={endThreadDrag}
                onPointerEnter={(event) => threadPrewarm.onPointerEnter(event, hostId, threadId)}
                onPointerLeave={threadPrewarm.onPointerLeave}
                onPointerDown={(event) => {
                  const plain = !(event.metaKey || event.ctrlKey || event.shiftKey || event.altKey);
                  if (event.button === 0 && plain) threadPrewarm.prewarm(hostId, threadId);
                }}
                onClick={onClick}
                onDoubleClick={(event) => {
                  event.preventDefault();
                  event.stopPropagation();
                  menu.rename(threadId);
                }}
                onPointerUp={(event) => onRenamePointerUp(event, threadId)}
                onKeyDown={(event) => {
                  if (event.key !== "Enter" && event.key !== " ") return;
                  event.preventDefault();
                  open();
                }}
                onContextMenu={onContextMenu}
              />
            }
          >
            <SidebarThreadRowContent
              thread={summary}
              terminalEntryPoint={terminalEntryPoint}
              terminalStatus={terminalStatusFromThreadState(terminal)}
              terminalCount={terminal.terminalIds.length}
              isActive={isActive}
              variant={variant}
              pendingStatusColorClass={
                status?.label === "Pending Approval" ? status.colorClass : null
              }
              titleAdornment={
                children.length > 0 ? (
                  <NestedThreadsToggle open={nested.open} onToggle={nested.toggle} />
                ) : undefined
              }
              suffix={pinned ? <HostLabel host={host} /> : undefined}
            />
            <div className="flex min-w-0 items-center">
              <ThreadRowTrailingCluster
                threadJumpLabel={threadJumpLabel}
                rightMetaChips={resolveThreadRowMetaChips({
                  thread: summary,
                  threadAutomations,
                  includeHandoffBadge: true,
                  handoffShownInAvatar:
                    !terminalEntryPoint &&
                    !isGenericChatThreadTitle(summary.title) &&
                    Boolean(summary.handoff?.sourceProvider),
                })}
                prChip={prChip}
                threadStatus={status}
                timestampToneClassName={tone}
                hoverActions={
                  <SidebarRowHoverActions threadId={scopedId}>
                    <div className="pointer-events-auto inline-flex items-center gap-2">
                      <ThreadPinToggleButton
                        pinned={isPinned}
                        presentation="inline"
                        toneClassName={tone}
                        onToggle={(event) => {
                          event.preventDefault();
                          event.stopPropagation();
                          menu.togglePinned(threadId);
                        }}
                      />
                      {summary.parentThreadId ? null : (
                        <ThreadArchiveActionButton
                          threadId={threadId}
                          toneClassName={tone}
                          onArchive={() => menu.archiveThread(threadId)}
                        />
                      )}
                      <ThreadDeleteActionButton
                        threadId={threadId}
                        toneClassName={tone}
                        onDelete={() => menu.deleteThread(threadId)}
                      />
                    </div>
                  </SidebarRowHoverActions>
                }
              />
            </div>
          </TooltipTrigger>
        </LazySidebarTooltip>
        {menu.dialogs}
      </SidebarMenuSubItem>
      {children.length > 0 ? (
        <SidebarNestedThreads
          open={nested.open}
          summary={summarizeRemoteChildren(hostId, children)}
          onToggle={nested.toggle}
        >
          {children.map((child) => (
            <RemoteThreadRow
              key={child.id}
              hostId={hostId}
              host={host}
              thread={child}
              activeThreadParam={activeThreadParam}
              section={null}
            />
          ))}
        </SidebarNestedThreads>
      ) : null}
    </>
  );
}

function flattenCatalogThreads(threads: RowChildren): RemoteCatalogThread[] {
  return threads.flatMap((thread) => [thread, ...flattenCatalogThreads(thread.children)]);
}

/** Counts a parent's nested sessions (all depths) and the failed ones from the host store. */
function summarizeRemoteChildren(hostId: HostId, children: RowChildren) {
  const summaries = hostStores.peek(hostId)?.getState().sidebarThreadSummaryById ?? {};
  const all = flattenCatalogThreads(children);
  return {
    count: all.length,
    failed: all.filter((child) => {
      const summary = summaries[child.id as ThreadId];
      return summary !== undefined && resolveSubagentThreadStatusKind(summary) === "failed";
    }).length,
  };
}

export interface RemotePinnedThread {
  readonly hostId: HostId;
  readonly projectId: ProjectId;
  readonly thread: RemoteCatalogThread;
}

/** A thread still on the list: not archived or snoozed. */
const live = (summary: SidebarThreadSummary | undefined): summary is SidebarThreadSummary =>
  summary !== undefined && !summary.archivedAt && summary.snoozedUntil == null;

const entry = (hostId: HostId, summary: SidebarThreadSummary): RemotePinnedThread => ({
  hostId,
  projectId: summary.projectId,
  thread: {
    id: summary.id,
    title: summary.title,
    state: threadState(summary),
    createdAt: summary.createdAt,
    updatedAt: summary.updatedAt ?? "",
    children: [],
  },
});

let snoozedCache: { inputs: readonly unknown[]; result: readonly RemotePinnedThread[] } | null =
  null;

/** Snoozed threads of connected hosts, for the sidebar's Snoozed section. */
function readRemoteSnoozedThreads(): readonly RemotePinnedThread[] {
  const hosts = hostStores
    .hostIds()
    .filter((hostId) => hostId !== LOCAL_HOST_ID && hostStores.status(hostId).status === "live")
    .map((hostId) => ({
      hostId,
      summaries: hostStores.get(hostId).getState().sidebarThreadSummaryById,
    }));
  const inputs = hosts.flatMap(({ hostId, summaries }) => [hostId, summaries]);
  const cached = snoozedCache;
  if (
    cached &&
    cached.inputs.length === inputs.length &&
    cached.inputs.every((input, index) => input === inputs[index])
  ) {
    return cached.result;
  }
  const result = hosts.flatMap(({ hostId, summaries }) =>
    Object.values(summaries)
      .filter(
        (summary) => summary.snoozedUntil != null && !summary.archivedAt && !summary.parentThreadId,
      )
      .toSorted((a, b) => (a.snoozedUntil ?? "").localeCompare(b.snoozedUntil ?? ""))
      .map((summary) => entry(hostId, summary)),
  );
  snoozedCache = { inputs, result };
  return result;
}

export function useRemoteSnoozedThreads(): readonly RemotePinnedThread[] {
  return useSyncExternalStore(hostStores.subscribe, readRemoteSnoozedThreads);
}

let pinnedCache: { inputs: readonly unknown[]; result: readonly RemotePinnedThread[] } | null =
  null;

/** Pinned threads of connected hosts, in pin order, for the sidebar's Pinned section. */
function readRemotePinnedThreads(): readonly RemotePinnedThread[] {
  const pins = usePinnedThreadsStore.getState().pinnedThreadIds;
  const hostIds = hostStores
    .hostIds()
    .filter((hostId) => hostId !== LOCAL_HOST_ID && hostStores.status(hostId).status === "live");
  const inputs = [
    pins,
    ...hostIds.flatMap((hostId) => [
      hostId,
      hostStores.get(hostId).getState().sidebarThreadSummaryById,
    ]),
  ];
  if (
    pinnedCache &&
    pinnedCache.inputs.length === inputs.length &&
    pinnedCache.inputs.every((input, index) => input === inputs[index])
  ) {
    return pinnedCache.result;
  }
  const seen = new Set<string>();
  const result: RemotePinnedThread[] = [];
  for (const scoped of pins) {
    const ref = unscopeThread(scoped);
    if (!hostIds.includes(ref.hostId)) continue;
    const summary = hostStores.get(ref.hostId).getState().sidebarThreadSummaryById[ref.threadId];
    if (!live(summary)) continue;
    seen.add(scoped);
    result.push(entry(ref.hostId, summary));
  }
  // Pinned on the host itself (its own sidebar) but not yet here.
  for (const hostId of hostIds) {
    const hostPinned = sortThreadsForSidebar(
      Object.values(hostStores.get(hostId).getState().sidebarThreadSummaryById).filter(
        (summary) =>
          summary.isPinned === true && live(summary) && !seen.has(scopeThread(hostId, summary.id)),
      ),
      "created_at",
      { attentionFirst: false },
    );
    for (const summary of hostPinned) {
      result.push(entry(hostId, summary));
    }
  }
  pinnedCache = { inputs, result };
  return result;
}

function subscribeRemotePinnedThreads(listener: () => void): () => void {
  const stopHosts = hostStores.subscribe(listener);
  const stopPins = usePinnedThreadsStore.subscribe(listener);
  return () => {
    stopHosts();
    stopPins();
  };
}

export function useRemotePinnedThreads(): readonly RemotePinnedThread[] {
  return useSyncExternalStore(subscribeRemotePinnedThreads, readRemotePinnedThreads);
}
