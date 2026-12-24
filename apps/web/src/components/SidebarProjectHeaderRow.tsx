// FILE: SidebarProjectHeaderRow.tsx
// Purpose: A project's header row in the sidebar (glyph, name, chevron, status, pin and hover
//          toolbar), shared by this computer's projects and a remote host's projects.
// Layer: Sidebar UI
// Exports: SidebarProjectHeaderRow, ProjectRunIndicatorDot

import type { ComponentProps, ReactNode } from "react";

import { PinStatusIcon, pinActionLabel } from "~/lib/pin";
import type { ProjectAppearance } from "~/lib/projectAppearance";
import { cn } from "~/lib/utils";
import {
  SIDEBAR_HEADER_LEADING_ACTION_CLASS_NAME,
  SIDEBAR_HEADER_LEADING_ACTION_REVEAL_CLASS_NAME,
  SIDEBAR_HEADER_ROW_CLASS_NAME,
  SIDEBAR_PROJECT_NAME_CLASS_NAME,
  SIDEBAR_ROW_LABEL_TEXT_CLASS_NAME,
  sidebarHoverRevealHideClassName,
} from "~/sidebarRowStyles";
import { ProjectDisclosureChevron, ProjectSidebarIcon } from "./ProjectSidebarIcon";
import type { ThreadStatusPill } from "./Sidebar.logic";
import { SidebarLeadingIcon } from "./SidebarLeadingIcon";
import { SidebarSectionToolbar } from "./SidebarSectionToolbar";
import { SidebarStatusTrailingGlyph } from "./SidebarStatusTrailingGlyph";
import { DisclosureChevron } from "./ui/DisclosureChevron";
import { SidebarMenuButton } from "./ui/sidebar";
import { StatusDot } from "./ui/status-chip";

// Same gap and tone as the Chats header chevron.
const PROJECT_ROW_CHEVRON_CLASS_NAME = "-ml-1 text-muted-foreground/79";

/** Pulsing green dot shown before a project name while a dev run is live. */
export function ProjectRunIndicatorDot({ className }: { className?: string }) {
  return (
    <StatusDot
      aria-hidden="true"
      title="Dev server running"
      className={cn("bg-emerald-400 motion-safe:animate-pulse", className)}
    />
  );
}

/** Render inside a `group/project-header relative` element. */
export function SidebarProjectHeaderRow(props: {
  name: string;
  cwd: string;
  appearance: ProjectAppearance | null | undefined;
  expanded: boolean;
  isPinned: boolean;
  isRunning: boolean;
  /** Combined status of the project's threads; shown only while the project is closed. */
  status: ThreadStatusPill | null;
  /** Null hides the pin and the toolbar: an offline host takes no changes. */
  onTogglePin: (() => void) | null;
  toolbar: ReactNode;
  /** Click, drag, keyboard and right-click behavior of the row itself. */
  buttonProps: ComponentProps<typeof SidebarMenuButton>;
}) {
  const { name, cwd, appearance, expanded, isPinned, isRunning, onTogglePin } = props;
  const { className: buttonClassName, ...buttonProps } = props.buttonProps;
  // Open folders leave the status signal to their visible thread rows.
  const collapsedStatus = expanded ? null : props.status;
  return (
    <>
      <SidebarMenuButton
        size="sm"
        className={cn(
          SIDEBAR_HEADER_ROW_CLASS_NAME,
          "hover:bg-[var(--sidebar-accent)] group-hover/project-header:bg-[var(--sidebar-accent)] group-hover/project-header:text-[var(--sidebar-accent-foreground)]",
          buttonClassName,
        )}
        {...buttonProps}
      >
        <SidebarLeadingIcon
          size="sm"
          tone={SIDEBAR_ROW_LABEL_TEXT_CLASS_NAME}
          className={
            onTogglePin === null
              ? undefined
              : isPinned
                ? "opacity-0"
                : sidebarHoverRevealHideClassName("project-header")
          }
        >
          <ProjectSidebarIcon cwd={cwd} expanded={expanded} appearance={appearance} />
        </SidebarLeadingIcon>
        {/* The hover toolbar's room is reserved on the *name* container (not the button) so
            only the truncating name yields to it; the trailing status stays put and fades in
            place instead of sliding left. Focus is read from the group because the name
            container itself is not focusable — the row's button is. */}
        <div
          className={cn(
            "flex min-w-0 flex-1 items-center gap-2 overflow-hidden transition-[padding] duration-150 ease-out",
            onTogglePin === null
              ? null
              : "group-hover/project-header:pr-[6.5rem] project-header-focus:pr-[6.5rem]",
          )}
        >
          {/* Sized to the name so the chevron follows it, like the Chats header. */}
          <span className={cn(SIDEBAR_PROJECT_NAME_CLASS_NAME, "flex-initial")}>{name}</span>
          {/* The pin covers a pinned project's glyph, folder included. */}
          {isPinned && onTogglePin !== null ? (
            <DisclosureChevron open={expanded} className={PROJECT_ROW_CHEVRON_CLASS_NAME} />
          ) : (
            <ProjectDisclosureChevron
              cwd={cwd}
              expanded={expanded}
              appearance={appearance}
              className={PROJECT_ROW_CHEVRON_CLASS_NAME}
            />
          )}
        </div>
        {isRunning || collapsedStatus ? (
          <span
            aria-label={collapsedStatus ? `Project status: ${collapsedStatus.label}` : undefined}
            title={collapsedStatus?.label}
            className={cn(
              "ml-auto flex min-w-[1.625rem] shrink-0 items-center justify-end gap-2 self-center",
              sidebarHoverRevealHideClassName("project-header"),
            )}
          >
            {isRunning ? <ProjectRunIndicatorDot /> : null}
            {collapsedStatus ? <SidebarStatusTrailingGlyph status={collapsedStatus} /> : null}
          </span>
        ) : null}
      </SidebarMenuButton>
      {onTogglePin === null ? null : (
        <>
          <button
            type="button"
            aria-label={pinActionLabel(name, isPinned)}
            aria-pressed={isPinned}
            title={pinActionLabel(name, isPinned)}
            className={cn(
              SIDEBAR_HEADER_LEADING_ACTION_CLASS_NAME,
              SIDEBAR_ROW_LABEL_TEXT_CLASS_NAME,
              isPinned
                ? "pointer-events-auto opacity-100"
                : SIDEBAR_HEADER_LEADING_ACTION_REVEAL_CLASS_NAME,
            )}
            onMouseDown={(event) => {
              event.preventDefault();
              event.stopPropagation();
            }}
            onClick={(event) => {
              event.preventDefault();
              event.stopPropagation();
              onTogglePin();
            }}
          >
            <PinStatusIcon pinned={isPinned} className="size-3.5" />
          </button>
          <SidebarSectionToolbar placement="overlay" revealOnHover>
            {props.toolbar}
          </SidebarSectionToolbar>
        </>
      )}
    </>
  );
}
