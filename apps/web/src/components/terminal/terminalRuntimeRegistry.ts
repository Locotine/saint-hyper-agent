// FILE: terminalRuntimeRegistry.ts
// Purpose: Keep a stable runtime map and delegate terminal lifecycle work to terminalRuntime.ts.
// Layer: Terminal runtime infrastructure
// Depends on: terminalRuntime.ts for lifecycle, terminalRuntimeTypes.ts for stable ids and contracts.

import { SearchAddon } from "@xterm/addon-search";
import { Terminal } from "@xterm/xterm";
import type { ThreadId } from "@saint/contracts";
import { LOCAL_HOST_ID, scopeThread, type HostId, type ScopedThreadId } from "@saint/shared/hostId";
import { registerTerminalRuntimeCleanup } from "../../lib/terminalStateCleanup";
import { useTerminalStateStore } from "../../terminalStateStore";

import {
  attachRuntimeToContainer,
  createRuntimeEntry,
  detachRuntimeFromContainer,
  disposeRuntimeEntry,
  syncRuntimeConfig,
  updateRuntimeViewState,
} from "./terminalRuntime";
import type {
  TerminalRuntimeConfig,
  TerminalRuntimeEntry,
  TerminalRuntimeStatus,
  TerminalRuntimeViewState,
} from "./terminalRuntimeTypes";
import { buildTerminalRuntimeKey } from "./terminalRuntimeTypes";

export { buildTerminalRuntimeKey, type TerminalRuntimeCallbacks } from "./terminalRuntimeTypes";

/** Warm LRU budget for detached, idle terminal runtimes before xterm instances are reclaimed. */
export const MAX_PARKED_TERMINAL_RUNTIMES = 12;
/** Idle duration after which a parked, evictable terminal runtime is reclaimed. */
export const PARKED_TERMINAL_IDLE_EVICTION_MS = 15 * 60 * 1000;

// --- Registry orchestration -------------------------------------------------

class TerminalRuntimeRegistry {
  private entries = new Map<string, TerminalRuntimeEntry>();
  private attachedKeys = new Set<string>();
  private idleSweepTimer: ReturnType<typeof setTimeout> | null = null;

  private isEntryProtected(entry: TerminalRuntimeEntry): boolean {
    if (this.attachedKeys.has(entry.runtimeKey) || entry.container != null) {
      return true;
    }
    if (
      entry.viewState?.isVisible ||
      entry.hasRunningSubprocess ||
      entry.providerAuthInstanceId !== undefined ||
      (entry.pendingWrites?.length ?? 0) > 0 ||
      entry.pendingInputWorkspaceNotify ||
      entry.workspaceActivityTimer != null ||
      entry.runtimeStatus === "connecting" ||
      entry.runtimeStatus === "replaying"
    ) {
      return true;
    }

    const terminalStateByThreadId = useTerminalStateStore.getState().terminalStateByThreadId;
    const scopedKey =
      entry.threadId.length > 0
        ? scopeThread(entry.hostId ?? LOCAL_HOST_ID, entry.threadId as ThreadId)
        : null;
    const threadTerminalState =
      (scopedKey ? terminalStateByThreadId[scopedKey] : undefined) ??
      (
        terminalStateByThreadId as Record<
          string,
          (typeof terminalStateByThreadId)[ScopedThreadId] | undefined
        >
      )[entry.threadId];
    if (
      threadTerminalState &&
      (threadTerminalState.runningTerminalIds.includes(entry.terminalId) ||
        threadTerminalState.terminalAttentionStatesById[entry.terminalId] !== undefined)
    ) {
      return true;
    }

    return false;
  }

  private clearIdleSweepTimer(): void {
    if (this.idleSweepTimer !== null) {
      clearTimeout(this.idleSweepTimer);
      this.idleSweepTimer = null;
    }
  }

  private scheduleIdleSweep(): void {
    this.clearIdleSweepTimer();
    const now = Date.now();
    let nextDelayMs: number | null = null;
    let hasParkedEntries = false;

    for (const entry of this.entries.values()) {
      if (this.attachedKeys.has(entry.runtimeKey) || entry.container != null) {
        continue;
      }
      hasParkedEntries = true;
      if (this.isEntryProtected(entry)) {
        continue;
      }
      const lastActiveAt = entry.lastActiveAt ?? now;
      const remainingMs = Math.max(0, lastActiveAt + PARKED_TERMINAL_IDLE_EVICTION_MS - now);
      if (nextDelayMs === null || remainingMs < nextDelayMs) {
        nextDelayMs = remainingMs;
      }
    }

    if (!hasParkedEntries || nextDelayMs === null) {
      return;
    }

    this.idleSweepTimer = setTimeout(() => {
      this.idleSweepTimer = null;
      this.evictParkedRuntimes();
    }, nextDelayMs);
  }

  evictParkedRuntimes(now = Date.now()): void {
    let parkedCount = 0;
    const evictableParked: Array<{ runtimeKey: string; lastActiveAt: number }> = [];

    for (const [runtimeKey, entry] of this.entries) {
      if (this.attachedKeys.has(runtimeKey) || entry.container != null) {
        continue;
      }
      parkedCount += 1;
      if (this.isEntryProtected(entry)) {
        continue;
      }
      const lastActiveAt = entry.lastActiveAt ?? now;
      if (now - lastActiveAt >= PARKED_TERMINAL_IDLE_EVICTION_MS) {
        this.disposeWithoutReschedule(runtimeKey);
        parkedCount -= 1;
        continue;
      }
      evictableParked.push({ runtimeKey, lastActiveAt });
    }

    if (parkedCount > MAX_PARKED_TERMINAL_RUNTIMES && evictableParked.length > 0) {
      evictableParked.sort((left, right) => left.lastActiveAt - right.lastActiveAt);
      for (const candidate of evictableParked) {
        if (parkedCount <= MAX_PARKED_TERMINAL_RUNTIMES) {
          break;
        }
        this.disposeWithoutReschedule(candidate.runtimeKey);
        parkedCount -= 1;
      }
    }

    this.scheduleIdleSweep();
  }

  private disposeWithoutReschedule(runtimeKey: string): void {
    const entry = this.entries.get(runtimeKey);
    if (!entry) return;
    this.attachedKeys.delete(runtimeKey);
    disposeRuntimeEntry(entry);
    this.entries.delete(runtimeKey);
  }

  attach(
    config: TerminalRuntimeConfig,
    viewState: TerminalRuntimeViewState,
    container: HTMLDivElement,
  ): { terminal: Terminal; searchAddon: SearchAddon; runtimeStatus: TerminalRuntimeStatus } {
    let entry = this.entries.get(config.runtimeKey);
    if (!entry) {
      entry = createRuntimeEntry(config);
      this.entries.set(config.runtimeKey, entry);
    } else {
      syncRuntimeConfig(entry, config);
    }

    entry.lastActiveAt = Date.now();
    this.attachedKeys.add(config.runtimeKey);
    attachRuntimeToContainer(entry, viewState, container);
    this.scheduleIdleSweep();
    return {
      terminal: entry.terminal,
      searchAddon: entry.searchAddon,
      runtimeStatus: entry.runtimeStatus,
    };
  }

  syncConfig(runtimeKey: string, config: TerminalRuntimeConfig): void {
    const entry = this.entries.get(runtimeKey);
    if (!entry) return;
    syncRuntimeConfig(entry, config);
  }

  setViewState(runtimeKey: string, viewState: TerminalRuntimeViewState): void {
    const entry = this.entries.get(runtimeKey);
    if (!entry) return;
    entry.lastActiveAt = Date.now();
    updateRuntimeViewState(entry, viewState);
    if (!this.attachedKeys.has(runtimeKey)) {
      this.scheduleIdleSweep();
    }
  }

  detach(runtimeKey: string): void {
    const entry = this.entries.get(runtimeKey);
    if (!entry) return;
    this.attachedKeys.delete(runtimeKey);
    entry.lastActiveAt = Date.now();
    detachRuntimeFromContainer(entry);
    this.evictParkedRuntimes();
  }

  dispose(runtimeKey: string): void {
    this.disposeWithoutReschedule(runtimeKey);
    this.scheduleIdleSweep();
  }

  disposeTerminal(threadId: string, terminalId: string, hostId: HostId = LOCAL_HOST_ID): void {
    this.dispose(buildTerminalRuntimeKey(threadId, terminalId, hostId));
  }

  disposeThread(threadId: string): void {
    for (const [runtimeKey, entry] of this.entries) {
      if (entry.threadId === threadId) {
        this.disposeWithoutReschedule(runtimeKey);
      }
    }
    this.scheduleIdleSweep();
  }

  disposeOrphanedThreads(activeThreadIds: ReadonlySet<string>): void {
    for (const [runtimeKey, entry] of this.entries) {
      if (!entry.providerAuthInstanceId && !activeThreadIds.has(entry.threadId)) {
        this.disposeWithoutReschedule(runtimeKey);
      }
    }
    this.scheduleIdleSweep();
  }

  focus(runtimeKey: string): void {
    const entry = this.entries.get(runtimeKey);
    if (!entry) return;
    entry.lastActiveAt = Date.now();
    entry.terminal.focus();
  }
}

export const terminalRuntimeRegistry = new TerminalRuntimeRegistry();
registerTerminalRuntimeCleanup((activeThreadIds) =>
  terminalRuntimeRegistry.disposeOrphanedThreads(activeThreadIds),
);
