// FILE: commandOutputContext.ts
// Purpose: Thread data and actions the transcript's command-output cards read without
//          threading them through every timeline row: the context window, the thread's
//          provider account and model, and the existing model picker / Saint Status dialog.
// Layer: Chat transcript context
// Provided by: ChatView, around the transcript.

import type { ProviderInstanceId, ProviderKind, ThreadId } from "@saint/contracts";
import { createContext } from "react";

import type { ContextWindowSnapshot } from "~/lib/contextWindow";

export interface CommandOutputContextValue {
  readonly threadId: ThreadId | null;
  readonly isServerThread: boolean;
  readonly contextWindow: ContextWindowSnapshot | null;
  readonly provider: ProviderKind | null;
  readonly providerInstanceId: ProviderInstanceId | undefined;
  /** Opens Saint's model picker (the composer's). */
  readonly onOpenModelPicker?: (() => void) | undefined;
  /** Opens Saint's Status dialog (the one `/status` opens). */
  readonly onOpenStatus?: (() => void) | undefined;
}

export const CommandOutputContext = createContext<CommandOutputContextValue | null>(null);
