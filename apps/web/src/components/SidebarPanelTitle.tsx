// FILE: SidebarPanelTitle.tsx
// Purpose: Title row at the top of a sidebar panel ("Settings", "Automations"), aligned with
//          the thread surface picker's title so every panel opens on the same baseline.
// Layer: Sidebar UI primitive

import type { ReactNode } from "react";
import { XIcon } from "~/lib/icons";
import { IconButton } from "./ui/icon-button";
import { useOptionalSidebar } from "./ui/sidebar";

/** Panel title type: display face at the title size (titles may use a fixed size). */
export const SIDEBAR_PANEL_TITLE_CLASS_NAME =
  "font-display min-w-0 truncate text-[17px] text-foreground";

export function SidebarPanelTitle({
  title,
  as: Heading = "h2",
  showMobileClose = false,
  children,
}: {
  title: string;
  /** "h1" where the panel title is the page's own title (a route with no other heading). */
  as?: "h1" | "h2";
  /** Renders a dismiss button when shown inside the mobile sidebar drawer. */
  showMobileClose?: boolean;
  children?: ReactNode;
}) {
  const sidebar = useOptionalSidebar();
  const canCloseMobile = showMobileClose && Boolean(sidebar?.isMobile && sidebar.openMobile);
  return (
    <div className="flex items-center gap-1 pt-1.5 pb-1 pr-2.5 pl-1.5">
      <Heading className="flex h-8 min-w-0 items-center px-2.5">
        <span className={SIDEBAR_PANEL_TITLE_CLASS_NAME}>{title}</span>
      </Heading>
      {children || canCloseMobile ? (
        <div className="ml-auto flex items-center gap-1.5">
          {children}
          {canCloseMobile ? (
            <IconButton
              variant="ghost"
              size="icon-xs"
              label="Close sidebar"
              tooltip="Close sidebar"
              tooltipSide="bottom"
              data-testid="mobile-sidebar-close-button"
              className="size-7 text-muted-foreground hover:text-foreground"
              onClick={() => sidebar?.setOpenMobile(false)}
            >
              <XIcon className="size-4" />
            </IconButton>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}
