// FILE: sidebarThreadRowGestures.ts
// Purpose: Single source for the pointer gestures every sidebar thread row shares —
//          double-click (plus touch double-tap) rename and right-click context menu —
//          so the classic list, the pinned list, and the activity feed behave alike.
// Layer: Sidebar UI helper
// Exports: createSidebarThreadRowGestures, useThreadRowDoubleTap, SidebarRowContextMenuPosition,
//          SidebarThreadRowGestureProps

import {
  useCallback,
  useRef,
  type MouseEvent as ReactMouseEvent,
  type PointerEvent as ReactPointerEvent,
} from "react";

import type { ThreadId } from "@saint/contracts";

export type SidebarRowContextMenuPosition = { x: number; y: number };

export type SidebarThreadRowGestureProps = {
  onDoubleClick: (event: ReactMouseEvent<HTMLElement>) => void;
  onPointerUp: (event: ReactPointerEvent<HTMLElement>) => void;
  onContextMenu: (event: ReactMouseEvent<HTMLElement>) => void;
};

const DOUBLE_TAP_MS = 320;

/** A row's `onPointerUp`: runs `onDoubleTap` for the second of two quick taps on one thread. */
export function useThreadRowDoubleTap(
  onDoubleTap: (threadId: ThreadId) => void,
): (event: ReactPointerEvent<HTMLElement>, threadId: ThreadId) => void {
  const lastTapRef = useRef<{ threadId: ThreadId; timestamp: number } | null>(null);
  return useCallback(
    (event, threadId) => {
      if (event.pointerType !== "touch" && event.pointerType !== "pen") return;
      const previousTap = lastTapRef.current;
      if (
        previousTap &&
        previousTap.threadId === threadId &&
        event.timeStamp - previousTap.timestamp <= DOUBLE_TAP_MS
      ) {
        event.preventDefault();
        event.stopPropagation();
        lastTapRef.current = null;
        onDoubleTap(threadId);
        return;
      }
      lastTapRef.current = { threadId, timestamp: event.timeStamp };
    },
    [onDoubleTap],
  );
}

/**
 * Builds the gesture props for one thread row. Both gestures stop propagation so a
 * row nested inside a project/group block never opens two menus (or renames while
 * its container also reacts).
 */
export function createSidebarThreadRowGestures({
  threadId,
  onRename,
  onRenamePointerUp,
  onContextMenu,
}: {
  threadId: ThreadId;
  onRename: (threadId: ThreadId) => void;
  /** Touch/pen double-tap fallback: pointer events, not dblclick, on touch devices. */
  onRenamePointerUp: (event: ReactPointerEvent<HTMLElement>, threadId: ThreadId) => void;
  onContextMenu: (threadId: ThreadId, position: SidebarRowContextMenuPosition) => void;
}): SidebarThreadRowGestureProps {
  return {
    onDoubleClick: (event) => {
      event.preventDefault();
      event.stopPropagation();
      onRename(threadId);
    },
    onPointerUp: (event) => {
      onRenamePointerUp(event, threadId);
    },
    onContextMenu: (event) => {
      event.preventDefault();
      event.stopPropagation();
      onContextMenu(threadId, { x: event.clientX, y: event.clientY });
    },
  };
}
