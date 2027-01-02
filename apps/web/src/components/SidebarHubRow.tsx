// FILE: SidebarHubRow.tsx
// Purpose: A hub in the sidebar (its coordinator row with the hub's threads below it) and an
//          archived hub, drawn the same for this computer's hubs and a connected host's.
// Layer: Sidebar UI
// Exports: SidebarHubRow, SidebarArchivedHubs

import type { ProjectAgentSummary } from "@saint/contracts";
import { useState, type ReactNode } from "react";

import { SettingsIcon } from "~/lib/icons";
import { cn } from "~/lib/utils";
import {
  sidebarHoverRevealHideClassName,
  SIDEBAR_HEADER_LEADING_ACTION_CLASS_NAME,
  SIDEBAR_HEADER_LEADING_ACTION_REVEAL_CLASS_NAME,
  SIDEBAR_HEADER_ROW_CLASS_NAME,
  SIDEBAR_NESTED_LIST_GAP_CLASS_NAME,
  SIDEBAR_NESTED_LIST_OFFSET_CLASS_NAME,
  SIDEBAR_PROJECT_NAME_CLASS_NAME,
  SIDEBAR_ROW_LABEL_TEXT_CLASS_NAME,
} from "~/sidebarRowStyles";
import { resolveCoordinatorAppearance } from "./chat/group/coordinatorAppearance";
import { SidebarIconButton } from "./SidebarIconButton";
import { SidebarLeadingIcon } from "./SidebarLeadingIcon";
import { SidebarCollapsibleSection } from "./SidebarListSection";
import { SidebarSectionToolbar } from "./SidebarSectionToolbar";
import { ThreadPinToggleButton } from "./ThreadPinToggleButton";
import { DisclosureChevron } from "./ui/DisclosureChevron";
import { DisclosureRegion } from "./ui/DisclosureRegion";
import {
  SidebarMenuButton,
  SidebarMenuItem,
  SidebarMenuSub,
  SidebarMenuSubButton,
  SidebarMenuSubItem,
} from "./ui/sidebar";

// The hub row's hover toolbar holds two actions (pin, settings); only the truncating
// name yields to it, so the trailing status fades in place instead of sliding.
const HUB_ROW_TOOLBAR_RESERVE_CLASS_NAME =
  "group-hover/project-header:pr-[3.25rem] project-header-focus:pr-[3.25rem]";

type MenuPosition = { x: number; y: number };

export function SidebarHubRow(props: {
  hubLabel: string;
  coordinatorLabel: string;
  summary: ProjectAgentSummary | null;
  active: boolean;
  needsAttention: boolean;
  hasThreads: boolean;
  expanded: boolean;
  /** Pins the coordinator; left out where it cannot be pinned (a connected host's hub). */
  pin?: { pinned: boolean; onToggle: () => void } | undefined;
  onToggleExpanded: () => void;
  onOpenCoordinator: (
    coordinatorThreadId: NonNullable<ProjectAgentSummary["coordinatorThreadId"]>,
  ) => void;
  onOpenSettings: (mode: "onboarding" | "edit") => void;
  onContextMenu: (position: MenuPosition) => void;
  /** The hub's thread rows. */
  children: ReactNode;
}) {
  const { hubLabel, coordinatorLabel, summary, hasThreads, expanded, pin } = props;
  const configured = summary?.configured === true;
  const appearance = resolveCoordinatorAppearance({
    coordinatorIcon: summary?.coordinatorIcon,
    coordinatorColor: summary?.coordinatorColor,
  });
  const CoordinatorGlyph = appearance.Icon;
  const toggleLabel = expanded ? "Hide threads" : "Show threads";
  const activate = () => {
    if (configured && summary?.coordinatorThreadId) {
      props.onOpenCoordinator(summary.coordinatorThreadId);
      return;
    }
    props.onOpenSettings("onboarding");
  };
  return (
    <SidebarMenuItem className="rounded-md">
      <div className="group/collapsible">
        {/* The coordinator IS the hub's row, laid out like a project row: clicking
            opens its chat, and on hover the leading glyph gives its slot to the
            thread disclosure while the toolbar replaces the trailing status. */}
        <div className="group/project-header relative">
          <SidebarMenuButton
            size="sm"
            isActive={props.active}
            data-thread-selection-safe
            className={cn(
              SIDEBAR_HEADER_ROW_CLASS_NAME,
              "cursor-pointer hover:bg-[var(--sidebar-accent)] group-hover/project-header:bg-[var(--sidebar-accent)] group-hover/project-header:text-[var(--sidebar-accent-foreground)]",
              props.active ? "bg-[var(--sidebar-accent)]" : null,
            )}
            aria-label={
              configured ? `Open ${coordinatorLabel}` : `Set up coordinator for ${hubLabel}`
            }
            onClick={activate}
            onContextMenu={(event) => {
              event.preventDefault();
              props.onContextMenu({ x: event.clientX, y: event.clientY });
            }}
          >
            <SidebarLeadingIcon
              size="sm"
              tone={SIDEBAR_ROW_LABEL_TEXT_CLASS_NAME}
              className={
                hasThreads
                  ? cn("invisible md:visible", sidebarHoverRevealHideClassName("project-header"))
                  : undefined
              }
            >
              <CoordinatorGlyph className={cn("size-4", appearance.iconClassName)} />
            </SidebarLeadingIcon>
            <div
              className={cn(
                "flex min-w-0 flex-1 items-center gap-2 overflow-hidden transition-[padding] duration-150 ease-out",
                configured ? HUB_ROW_TOOLBAR_RESERVE_CLASS_NAME : null,
              )}
            >
              <span className={SIDEBAR_PROJECT_NAME_CLASS_NAME}>
                {configured ? coordinatorLabel : hubLabel}
              </span>
            </div>
            {configured ? null : (
              <span className="shrink-0 text-ui-xs text-muted-foreground/70">Set up</span>
            )}
            {props.needsAttention ? (
              <span
                className={cn(
                  "ml-auto flex shrink-0 items-center",
                  sidebarHoverRevealHideClassName("project-header"),
                )}
              >
                <span
                  className="mr-1 size-1.5 shrink-0 rounded-full bg-amber-500 dark:bg-amber-300/90"
                  aria-hidden
                  title="A thread needs you"
                />
                <span className="sr-only">A thread needs you</span>
              </span>
            ) : null}
          </SidebarMenuButton>
          <button
            type="button"
            className={cn(
              SIDEBAR_HEADER_LEADING_ACTION_CLASS_NAME,
              SIDEBAR_ROW_LABEL_TEXT_CLASS_NAME,
              hasThreads
                ? cn(
                    SIDEBAR_HEADER_LEADING_ACTION_REVEAL_CLASS_NAME,
                    "pointer-events-auto opacity-100 md:pointer-events-none md:opacity-0",
                  )
                : "invisible",
            )}
            aria-label={`${toggleLabel} in ${hubLabel}`}
            aria-expanded={expanded}
            tabIndex={hasThreads ? 0 : -1}
            onMouseDown={(event) => {
              event.preventDefault();
              event.stopPropagation();
            }}
            onClick={(event) => {
              event.preventDefault();
              event.stopPropagation();
              props.onToggleExpanded();
            }}
          >
            <DisclosureChevron open={expanded} className="size-3.5 shrink-0" />
          </button>
          {configured ? (
            <SidebarSectionToolbar placement="overlay" revealOnHover>
              {pin ? (
                <ThreadPinToggleButton
                  pinned={pin.pinned}
                  presentation="inline"
                  targetLabel="coordinator"
                  toneClassName="text-muted-foreground/79"
                  onToggle={(event) => {
                    event.preventDefault();
                    event.stopPropagation();
                    pin.onToggle();
                  }}
                />
              ) : null}
              <SidebarIconButton
                icon={SettingsIcon}
                label={`Hub settings for ${hubLabel}`}
                tooltip="Hub settings"
                tooltipSide="top"
                onClick={(event) => {
                  event.preventDefault();
                  event.stopPropagation();
                  props.onOpenSettings("edit");
                }}
              />
            </SidebarSectionToolbar>
          ) : null}
        </div>
        <DisclosureRegion open={expanded} className={SIDEBAR_NESTED_LIST_OFFSET_CLASS_NAME}>
          <SidebarMenuSub
            className={cn(
              "mx-0 my-0 w-full translate-x-0 border-l-0 px-0 py-0",
              SIDEBAR_NESTED_LIST_GAP_CLASS_NAME,
            )}
          >
            {props.children}
          </SidebarMenuSub>
        </DisclosureRegion>
      </div>
    </SidebarMenuItem>
  );
}

/** The folded "Archived hubs" list. */
export function SidebarArchivedHubs<Id extends string>(props: {
  hubs: readonly { id: Id; label: string; coordinatorIcon: string | null | undefined }[];
  onContextMenu: (id: Id, position: MenuPosition) => void;
  onUnarchive: (id: Id) => void;
}) {
  const [open, setOpen] = useState(false);
  if (props.hubs.length === 0) return null;
  return (
    <SidebarCollapsibleSection
      label="Archived hubs"
      open={open}
      onToggle={() => setOpen((current) => !current)}
      className="pt-3"
    >
      <SidebarMenuSub
        className={cn(
          "mx-0 my-0 w-full translate-x-0 border-l-0 px-0 py-0",
          SIDEBAR_NESTED_LIST_GAP_CLASS_NAME,
        )}
      >
        {props.hubs.map((hub) => {
          const ArchivedGlyph = resolveCoordinatorAppearance({
            coordinatorIcon: hub.coordinatorIcon,
          }).Icon;
          return (
            <SidebarMenuSubItem key={hub.id} className="group/archived-row relative w-full">
              <SidebarMenuSubButton
                render={<div role="button" tabIndex={0} />}
                size="sm"
                className={cn(
                  "text-muted-foreground max-md:pr-24 pointer-coarse:pr-24",
                  SIDEBAR_ROW_LABEL_TEXT_CLASS_NAME,
                )}
                aria-label={`Archived hub ${hub.label}`}
                onContextMenu={(event) => {
                  event.preventDefault();
                  props.onContextMenu(hub.id, { x: event.clientX, y: event.clientY });
                }}
              >
                <ArchivedGlyph className="size-3.5 shrink-0" />
                <span className="min-w-0 flex-1 truncate">{hub.label}</span>
              </SidebarMenuSubButton>
              <button
                type="button"
                className={cn(
                  "sidebar-icon-button absolute right-1.5 top-1/2 z-20 -translate-y-1/2 cursor-pointer rounded-sm px-1 text-ui-xs text-muted-foreground transition-opacity hover:text-foreground focus-visible:outline-hidden focus-visible:ring-1 focus-visible:ring-ring",
                  // Hover reveals it; a phone or touch screen always shows it.
                  "md:pointer-fine:pointer-events-none md:pointer-fine:opacity-0 md:pointer-fine:group-hover/archived-row:pointer-events-auto md:pointer-fine:group-hover/archived-row:opacity-100 md:pointer-fine:focus-visible:pointer-events-auto md:pointer-fine:focus-visible:opacity-100",
                )}
                aria-label={`Unarchive ${hub.label}`}
                onClick={(event) => {
                  event.preventDefault();
                  event.stopPropagation();
                  props.onUnarchive(hub.id);
                }}
              >
                Unarchive
              </button>
            </SidebarMenuSubItem>
          );
        })}
      </SidebarMenuSub>
    </SidebarCollapsibleSection>
  );
}
