// FILE: officeChrome.tsx
// Purpose: Small pieces the Word, Excel and PowerPoint viewers share.
// Layer: Web file-preview chrome

import type { KeyboardEvent as ReactKeyboardEvent, ReactNode } from "react";

import { Loader2Icon } from "~/lib/icons";
import { cn, isMacNavigatorPlatform } from "~/lib/utils";
import {
  CHAT_SURFACE_HEADER_DIVIDER_CLASS_NAME,
  ChatHeaderIconButton,
} from "../chat/chatHeaderControls";
import { Alert, AlertDescription } from "../ui/alert";

export const FILE_SURFACE_SUBHEADER_CLASS = cn(
  "flex h-9 shrink-0 items-center gap-2 px-3 text-ui-sm text-muted-foreground",
  CHAT_SURFACE_HEADER_DIVIDER_CLASS_NAME,
);

export function FileSurfaceAction(props: {
  readonly label: string;
  readonly disabled?: boolean;
  readonly onPress: () => void;
  readonly children: ReactNode;
}) {
  return (
    <ChatHeaderIconButton
      type="button"
      label={props.label}
      title={props.label}
      disabled={props.disabled}
      onClick={props.onPress}
    >
      {props.children}
    </ChatHeaderIconButton>
  );
}

export function FileSurfaceNotice(props: { readonly children: ReactNode }) {
  return (
    <Alert
      variant="warning"
      size="sm"
      role="status"
      className="shrink-0 rounded-none border-x-0 border-t-0"
    >
      <AlertDescription>{props.children}</AlertDescription>
    </Alert>
  );
}

export function FileSurfaceLoading() {
  return (
    <div
      role="status"
      aria-label="Loading document..."
      className="flex min-h-0 flex-1 items-center justify-center"
    >
      <Loader2Icon className="size-4 animate-spin opacity-60" aria-hidden="true" />
    </div>
  );
}

/** Cmd/Ctrl+A inside a document selects only that document, not the whole app. */
export function selectRenderedContentOnSelectAll(event: ReactKeyboardEvent<HTMLElement>) {
  const command = isMacNavigatorPlatform() ? event.metaKey : event.ctrlKey;
  if (
    !command ||
    event.shiftKey ||
    event.altKey ||
    event.defaultPrevented ||
    event.key.toLowerCase() !== "a"
  ) {
    return;
  }
  event.preventDefault();
  document.getSelection()?.selectAllChildren(event.currentTarget);
}
