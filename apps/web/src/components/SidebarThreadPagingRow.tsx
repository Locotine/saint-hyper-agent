// FILE: SidebarThreadPagingRow.tsx
// Purpose: The "Show more" / "Show less" row under a project's threads, shared by this
//          computer's projects and a remote host's projects, with the page sizes both use.
// Layer: Sidebar UI
// Exports: SidebarThreadPagingRow, THREAD_PREVIEW_LIMIT, THREAD_PREVIEW_PAGE_SIZE,
//          preventFocusOnMouseDown

import type { MouseEvent } from "react";

import { cn } from "~/lib/utils";
import { SidebarMenuSubButton, SidebarMenuSubItem } from "./ui/sidebar";

export const THREAD_PREVIEW_LIMIT = 5;
// Each "Show more" click reveals this many extra rows; "Show less" hides them again page by page.
export const THREAD_PREVIEW_PAGE_SIZE = 5;

// Mouse clicks must not focus the paging buttons, or the focus ring lingers as a solid block
// after the click; they should only light up on hover/press. Keyboard focus is unaffected.
export const preventFocusOnMouseDown = (event: MouseEvent) => {
  event.preventDefault();
};

const PAGING_BUTTON_CLASS_NAME =
  "h-7 translate-x-0 justify-start rounded-lg text-left text-ui text-muted-foreground/79 hover:bg-transparent hover:text-foreground active:bg-transparent active:text-foreground";

export function SidebarThreadPagingRow(props: {
  canShowMore: boolean;
  canShowLess: boolean;
  onShowMore: () => void;
  onShowLess: () => void;
}) {
  if (!props.canShowMore && !props.canShowLess) return null;
  return (
    <SidebarMenuSubItem className="w-full">
      <div className="flex w-full items-center gap-1">
        {props.canShowMore ? (
          <SidebarMenuSubButton
            render={<button type="button" />}
            data-thread-selection-safe
            size="sm"
            className={cn(PAGING_BUTTON_CLASS_NAME, "flex-1 pr-2 pl-8")}
            onMouseDown={preventFocusOnMouseDown}
            onClick={props.onShowMore}
          >
            <span>Show more</span>
          </SidebarMenuSubButton>
        ) : null}
        {props.canShowLess ? (
          <SidebarMenuSubButton
            render={<button type="button" />}
            data-thread-selection-safe
            size="sm"
            className={cn(
              PAGING_BUTTON_CLASS_NAME,
              // Keep the left indent when "Show less" is the only affordance left.
              props.canShowMore ? "w-auto flex-none px-2" : "flex-1 pr-2 pl-8",
            )}
            onMouseDown={preventFocusOnMouseDown}
            onClick={props.onShowLess}
          >
            <span>Show less</span>
          </SidebarMenuSubButton>
        ) : null}
      </div>
    </SidebarMenuSubItem>
  );
}
