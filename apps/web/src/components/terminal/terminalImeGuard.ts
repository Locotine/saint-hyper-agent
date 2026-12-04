// FILE: terminalImeGuard.ts
// Purpose: Stabilizes IME input (WebKitGTK + fcitx5/ibus, including fcitx5-lotus Preedit and
//          Uinput/backspace-replacement modes) inside xterm.js. Composition commits are sent
//          synchronously; text the IME inserts outside a composition is sent by Saint directly and
//          the hidden helper textarea is emptied, so xterm's textarea diffing
//          (`_handleAnyTextareaChanges`) can never resend or mangle accumulated old text.
// Layer: Terminal runtime utility
// Exports: createTerminalImeGuard, attachTerminalImeGuard, isTerminalImeDebugEnabled

import {
  normalizeTerminalImeCommitData,
  normalizeTerminalInputData,
} from "./terminalInputNormalization";

// WebKitGTK / Safari can fire a duplicate `input` (`insertText`) or leaked committing `keydown`
// synchronously right after `compositionend` (WebKit #165004). Keep the dedup windows tight so
// rapid subsequent human typing is never swallowed.
const POST_COMPOSITION_INPUT_DEDUP_MS = 40;
const POST_COMPOSITION_SPACE_DEDUP_MS = 25;

const DEL = "\u007f";

/** localStorage key that turns on console tracing of terminal IME events (off by default). */
export const TERMINAL_IME_DEBUG_STORAGE_KEY = "saint.debug.terminalIme";

export interface TerminalImeGuardOptions {
  readonly onCommit: (data: string) => void;
  /** Empties xterm's helper textarea; called only while no composition is active. */
  readonly resetTextarea?: () => void;
  readonly now?: () => number;
  readonly schedule?: (fn: () => void) => () => void;
}

export interface TerminalImeInputEventLike {
  readonly inputType?: string | null;
  readonly data?: string | null;
}

export interface TerminalImeKeyDownEventLike {
  readonly key: string;
  readonly keyCode?: number;
  readonly isComposing?: boolean;
  readonly ctrlKey?: boolean;
  readonly metaKey?: boolean;
  readonly altKey?: boolean;
}

/**
 * What to do with an `input` event before xterm sees it:
 * - `pass`: let xterm handle it (composition-internal or unrelated input types).
 * - `suppress`: drop it (duplicate of a commit Saint already sent, or preedit insertion).
 * - `handled`: Saint already sent the text itself; drop it and empty the textarea.
 */
export type TerminalImeInputDecision = "pass" | "suppress" | "handled";

export interface TerminalImeGuard {
  readonly isComposing: () => boolean;
  readonly handleCompositionStart: () => void;
  readonly handleCompositionEnd: (rawData: string) => void;
  readonly handleInputEvent: (event: TerminalImeInputEventLike) => TerminalImeInputDecision;
  readonly shouldSuppressInputEvent: (event: TerminalImeInputEventLike) => boolean;
  readonly shouldSuppressKeyDown: (event: TerminalImeKeyDownEventLike) => boolean;
  readonly filterOnData: (rawData: string) => string | null;
  readonly dispose: () => void;
}

function defaultSchedule(fn: () => void): () => void {
  const id = globalThis.setTimeout(fn, 0);
  return () => {
    globalThis.clearTimeout(id);
  };
}

export function createTerminalImeGuard(options: TerminalImeGuardOptions): TerminalImeGuard {
  const now = options.now ?? (() => performance.now());
  const schedule = options.schedule ?? defaultSchedule;

  let composing = false;
  let pendingXtermFlushText: string | null = null;
  let cancelPendingFlush: (() => void) | null = null;
  let lastCommittedText = "";
  let lastCompositionEndAt = -Infinity;
  let sawNormalKeyDownSinceEnd = false;
  // Printable key from the last non-IME keydown. xterm sends it itself (keydown/keypress), but
  // WebKitGTK + fcitx5/ibus can still fire `insertText` for it (e.g. Space); that echo must not be
  // sent again. Cleared by the next keydown or the matching input.
  let xtermHandledKey: string | null = null;

  const clearPendingFlush = () => {
    cancelPendingFlush?.();
    cancelPendingFlush = null;
    pendingXtermFlushText = null;
  };

  const isPostCompositionDuplicate = (rawData: string) =>
    rawData.length > 0 &&
    lastCommittedText.length > 0 &&
    !sawNormalKeyDownSinceEnd &&
    now() - lastCompositionEndAt <= POST_COMPOSITION_INPUT_DEDUP_MS &&
    normalizeTerminalImeCommitData(rawData) === lastCommittedText;

  const handleInputEvent = (event: TerminalImeInputEventLike): TerminalImeInputDecision => {
    const inputType = event.inputType ?? "";
    const rawData = event.data ?? "";
    switch (inputType) {
      case "insertText":
      case "insertReplacementText":
      case "insertFromComposition": {
        if (composing) {
          // Preedit insertions belong to xterm's composition tracking; the commit is sent at
          // compositionend.
          return inputType === "insertReplacementText" ? "pass" : "suppress";
        }
        if (isPostCompositionDuplicate(rawData)) return "suppress";
        if (inputType === "insertFromComposition") return "pass";
        const data = normalizeTerminalImeCommitData(rawData);
        if (data.length === 0) return "suppress";
        if (xtermHandledKey !== null && data === xtermHandledKey) {
          xtermHandledKey = null;
          return "suppress";
        }
        xtermHandledKey = null;
        options.onCommit(data);
        return "handled";
      }
      case "deleteContentBackward": {
        // Only IME delete-surrounding reaches here: xterm cancels the Backspace keydown itself.
        if (composing) return "pass";
        options.onCommit(DEL);
        return "handled";
      }
      default:
        return "pass";
    }
  };

  return {
    isComposing: () => composing,

    handleCompositionStart: () => {
      composing = true;
      // Keep any pending flush latch: when a commit is immediately followed by a new composition
      // (same keystroke), xterm's delayed flush still sends the previous commit and must be
      // dropped. The latch clears itself on its own timer.
    },

    handleCompositionEnd: (rawData: string) => {
      composing = false;
      lastCompositionEndAt = now();
      sawNormalKeyDownSinceEnd = false;
      clearPendingFlush();

      const normalized = normalizeTerminalImeCommitData(rawData);
      if (normalized.length === 0) {
        lastCommittedText = "";
        return;
      }

      lastCommittedText = normalized;
      pendingXtermFlushText = normalized;
      // Registered in the bubble phase after xterm's `compositionend` handler, so this timer runs
      // strictly after xterm's own `setTimeout(..., 0)` flush and clears the suppression latch.
      cancelPendingFlush = schedule(() => {
        cancelPendingFlush = null;
        pendingXtermFlushText = null;
        if (!composing) options.resetTextarea?.();
      });
      options.onCommit(normalized);
    },

    handleInputEvent,

    shouldSuppressInputEvent: (event: TerminalImeInputEventLike) => {
      const inputType = event.inputType ?? "";
      if (inputType !== "insertText" && inputType !== "insertFromComposition") {
        return false;
      }
      if (composing) return true;
      return isPostCompositionDuplicate(event.data ?? "");
    },

    shouldSuppressKeyDown: (event: TerminalImeKeyDownEventLike) => {
      xtermHandledKey = null;
      if (event.isComposing || event.keyCode === 229) {
        return false;
      }
      sawNormalKeyDownSinceEnd = true;
      const printable =
        [...event.key].length === 1 && !event.ctrlKey && !event.metaKey && !event.altKey;
      if (printable) xtermHandledKey = normalizeTerminalImeCommitData(event.key);
      if (
        !event.ctrlKey &&
        !event.metaKey &&
        !event.altKey &&
        (event.key === " " || event.key === " ") &&
        lastCommittedText.endsWith(" ") &&
        now() - lastCompositionEndAt <= POST_COMPOSITION_SPACE_DEDUP_MS
      ) {
        lastCommittedText = "";
        xtermHandledKey = null;
        return true;
      }
      return false;
    },

    filterOnData: (rawData: string) => {
      const normalized = normalizeTerminalInputData(rawData);
      if (pendingXtermFlushText !== null) {
        // Suppress xterm's `_finalizeComposition(true)` full echo or `_finalizeComposition(false)`
        // truncated prefix (when `_compositionPosition.end` was still stale at keydown time).
        // Compare composed forms: the pending text is NFC, xterm reads the raw textarea.
        const composed = normalizeTerminalImeCommitData(normalized);
        if (
          composed.length === 0 ||
          composed === pendingXtermFlushText ||
          pendingXtermFlushText.startsWith(composed)
        ) {
          clearPendingFlush();
          return null;
        }
      }
      return normalized.length > 0 ? normalized : null;
    },

    dispose: () => {
      composing = false;
      clearPendingFlush();
      lastCommittedText = "";
      xtermHandledKey = null;
    },
  };
}

export function isTerminalImeDebugEnabled(): boolean {
  try {
    return globalThis.localStorage?.getItem(TERMINAL_IME_DEBUG_STORAGE_KEY) === "1";
  } catch {
    return false;
  }
}

function traceImeEvent(event: Event): void {
  const base = { t: Math.round(performance.now() * 10) / 10, type: event.type };
  if (event instanceof KeyboardEvent) {
    console.debug("[terminal-ime]", {
      ...base,
      key: event.key,
      keyCode: event.keyCode,
      isComposing: event.isComposing,
    });
  } else if (event instanceof CompositionEvent) {
    console.debug("[terminal-ime]", { ...base, data: event.data });
  } else if (event instanceof InputEvent) {
    console.debug("[terminal-ime]", { ...base, inputType: event.inputType, data: event.data });
  } else {
    console.debug("[terminal-ime]", base);
  }
}

export interface AttachedTerminalImeGuard {
  readonly isComposing: () => boolean;
  readonly filterOnData: (rawData: string) => string | null;
  readonly dispose: () => void;
}

const TRACED_EVENT_TYPES = [
  "keydown",
  "keyup",
  "compositionstart",
  "compositionupdate",
  "compositionend",
  "beforeinput",
  "input",
] as const;

/**
 * Attaches capture/bubble IME guards onto a terminal's wrapper element (parent of xterm's helper
 * `<textarea>`):
 * - Capture `input` and `keydown` run strictly before xterm's listeners on `<textarea>`.
 * - Bubble `compositionend` runs immediately after xterm hides its preedit overlay and queues its
 *   `setTimeout(..., 0)` flush, letting us commit `event.data` synchronously in the exact order.
 */
export function attachTerminalImeGuard(
  wrapper: HTMLElement,
  onCommit: (data: string) => void,
): AttachedTerminalImeGuard {
  const resetTextarea = () => {
    const textarea = wrapper.querySelector<HTMLTextAreaElement>("textarea.xterm-helper-textarea");
    if (textarea && textarea.value.length > 0) textarea.value = "";
  };
  const guard = createTerminalImeGuard({ onCommit, resetTextarea });
  const debug = isTerminalImeDebugEnabled();

  const onCompositionStart = () => {
    guard.handleCompositionStart();
  };
  const onCompositionEnd = (event: CompositionEvent) => {
    guard.handleCompositionEnd(event.data ?? "");
  };
  const onInputCapture = (event: Event) => {
    const decision = guard.handleInputEvent(event as InputEvent);
    if (decision === "pass") return;
    event.stopImmediatePropagation();
    if (!guard.isComposing()) resetTextarea();
  };
  const onKeyDownCapture = (event: KeyboardEvent) => {
    if (guard.shouldSuppressKeyDown(event)) {
      event.preventDefault();
      event.stopPropagation();
    }
  };

  // Tracing listeners go first so they still see events the guard stops.
  if (debug) {
    for (const type of TRACED_EVENT_TYPES) wrapper.addEventListener(type, traceImeEvent, true);
  }
  wrapper.addEventListener("compositionstart", onCompositionStart, true);
  wrapper.addEventListener("compositionend", onCompositionEnd, false);
  wrapper.addEventListener("input", onInputCapture, true);
  wrapper.addEventListener("keydown", onKeyDownCapture, true);

  return {
    isComposing: guard.isComposing,
    filterOnData: (rawData) => {
      if (debug) console.debug("[terminal-ime]", { type: "onData", data: rawData });
      return guard.filterOnData(rawData);
    },
    dispose: () => {
      wrapper.removeEventListener("compositionstart", onCompositionStart, true);
      wrapper.removeEventListener("compositionend", onCompositionEnd, false);
      wrapper.removeEventListener("input", onInputCapture, true);
      wrapper.removeEventListener("keydown", onKeyDownCapture, true);
      if (debug) {
        for (const type of TRACED_EVENT_TYPES) {
          wrapper.removeEventListener(type, traceImeEvent, true);
        }
      }
      guard.dispose();
    },
  };
}
