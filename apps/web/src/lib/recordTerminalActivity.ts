// FILE: recordTerminalActivity.ts
// Purpose: Shows what a terminal does (busy, waiting, which agent runs in it) in the sidebar and
//          tabs, also for a terminal that is not open, on this computer or a connected host.
// Layer: Web terminal helper
// Exports: recordTerminalActivity

import { ThreadId, type TerminalEvent } from "@saint/contracts";
import { scopeThread, type HostId } from "@saint/shared/hostId";
import { defaultTerminalTitleForCliKind } from "@saint/shared/terminalThreads";

import { terminalActivityFromEvent } from "../terminalActivity";
import { selectThreadTerminalState, useTerminalStateStore } from "../terminalStateStore";

export function recordTerminalActivity(hostId: HostId, event: TerminalEvent): void {
  const threadId = scopeThread(hostId, ThreadId.makeUnsafe(event.threadId));
  const terminalStore = useTerminalStateStore.getState();
  if (event.type === "activity") {
    const currentCliKind =
      selectThreadTerminalState(terminalStore.terminalStateByThreadId, threadId)
        .terminalCliKindsById[event.terminalId] ?? null;
    if (event.cliKind || currentCliKind !== null) {
      terminalStore.setTerminalMetadata(threadId, event.terminalId, {
        cliKind: event.cliKind,
        label: event.cliKind ? defaultTerminalTitleForCliKind(event.cliKind) : "Terminal",
      });
    }
  }
  const activity = terminalActivityFromEvent(event);
  if (activity) terminalStore.setTerminalActivity(threadId, event.terminalId, activity);
}
