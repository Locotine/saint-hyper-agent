// FILE: useComposerSingleRow.ts
// Purpose: Decides whether a started thread's composer renders as one pill row
// (+ / editor / mic / send) or the full block.
// A newline, or a draft line wider than the row's editor slot, expands it to the block;
// it collapses back once the line fits that slot again. The slot width is recorded while
// the row shows, so the block never collapses into a row that would wrap at once.
// Layer: Chat composer layout
// Exports: useComposerSingleRow

import { useLayoutEffect, useRef, useState, type RefObject } from "react";

const EDITOR_SELECTOR = '[data-testid="composer-editor"]';
const SURFACE_SELECTOR = "[data-chat-composer-surface]";
/** Share of the surface assumed to be row chrome before the row has ever been measured. */
const UNMEASURED_ROW_CHROME_SHARE = 0.5;
/** A line must clear the slot by this much to stay in single-row mode. */
const SLOT_FIT_MARGIN_PX = 2;
/** Extra margin required to collapse back from block -> single-row so inline chips (which
 *  carry horizontal margins excluded from Range.getBoundingClientRect), word-wrap boundaries,
 *  and classic non-overlay scrollbars (Linux WebKitGTK) cannot oscillate row ↔ block forever. */
const COLLAPSE_HYSTERESIS_PX = 24;
/** Hard circuit-breaker: if row ↔ block flips this many times within the window for the same
 *  prompt (e.g. a scrollbar-width jump or async chip measurement), latch into block mode. */
const OSCILLATION_FLIP_WINDOW_MS = 500;
const OSCILLATION_MAX_FLIPS_IN_WINDOW = 3;

export interface ComposerSingleRowOscillationState {
  readonly prompt: string;
  readonly flipTimestamps: readonly number[];
  readonly latchedBlock: boolean;
}

export function createComposerSingleRowOscillationState(
  prompt = "",
): ComposerSingleRowOscillationState {
  return { prompt, flipTimestamps: [], latchedBlock: false };
}

/**
 * Tracks rapid row ↔ block flips for an unchanged prompt. Once a prompt oscillates at least
 * `OSCILLATION_MAX_FLIPS_IN_WINDOW` times within `OSCILLATION_FLIP_WINDOW_MS`, latches `fits`
 * to `false` (block mode) until the prompt changes or clears.
 */
export function applyComposerSingleRowOscillationGuard(input: {
  readonly state: ComposerSingleRowOscillationState;
  readonly prompt: string;
  readonly currentFits: boolean;
  readonly proposedFits: boolean;
  readonly nowMs: number;
}): {
  readonly fits: boolean;
  readonly nextState: ComposerSingleRowOscillationState;
} {
  const { prompt, currentFits, proposedFits, nowMs } = input;
  const state =
    input.state.prompt === prompt ? input.state : createComposerSingleRowOscillationState(prompt);

  if (state.latchedBlock) {
    return { fits: false, nextState: state };
  }
  if (proposedFits === currentFits) {
    return { fits: proposedFits, nextState: state };
  }

  const recent = state.flipTimestamps.filter((ts) => nowMs - ts <= OSCILLATION_FLIP_WINDOW_MS);
  recent.push(nowMs);
  if (recent.length >= OSCILLATION_MAX_FLIPS_IN_WINDOW) {
    return {
      fits: false,
      nextState: { prompt, flipTimestamps: recent, latchedBlock: true },
    };
  }
  return {
    fits: proposedFits,
    nextState: { prompt, flipTimestamps: recent, latchedBlock: false },
  };
}

export interface ComposerSingleRowDecisionInput {
  readonly prompt: string;
  readonly singleRow: boolean;
  readonly surfaceWidth: number;
  readonly slotWidth: number;
  readonly lineWidth: number;
  readonly lastOverflow: { readonly prompt: string; readonly surfaceWidth: number } | null;
}

export interface ComposerSingleRowDecision {
  readonly fits: boolean;
  readonly nextLastOverflow: { readonly prompt: string; readonly surfaceWidth: number } | null;
}

/**
 * Pure decision function for single-row ↔ block transitions with hysteresis and latching.
 * Expanding from row -> block latches `(prompt, surfaceWidth)` so a line that wrapped inside
 * the narrow row slot can never immediately bounce back to row mode once unwrapped in the
 * wider block slot.
 */
export function resolveComposerSingleRowDecision(
  input: ComposerSingleRowDecisionInput,
): ComposerSingleRowDecision {
  const { prompt, singleRow, surfaceWidth, slotWidth, lineWidth, lastOverflow } = input;
  if (prompt.includes("\n")) {
    return { fits: false, nextLastOverflow: null };
  }

  if (singleRow) {
    const fitsRow = lineWidth <= slotWidth - SLOT_FIT_MARGIN_PX;
    return {
      fits: fitsRow,
      nextLastOverflow: fitsRow ? null : { prompt, surfaceWidth },
    };
  }

  // Already in block mode: refuse to collapse back for the same (or longer) prompt at the
  // same (or narrower) surface width that just overflowed the single-row slot.
  if (
    lastOverflow !== null &&
    prompt.length >= lastOverflow.prompt.length &&
    surfaceWidth <= lastOverflow.surfaceWidth + 1
  ) {
    return { fits: false, nextLastOverflow: lastOverflow };
  }

  const fitsWithHysteresis = lineWidth <= slotWidth - COLLAPSE_HYSTERESIS_PX;
  return {
    fits: fitsWithHysteresis,
    nextLastOverflow: fitsWithHysteresis ? null : lastOverflow,
  };
}

/** Horizontal margins of inline descendant elements (e.g. link/mention chips with `mx-0.5`),
 *  which CSS line-breaking includes but `Range.getBoundingClientRect()` can undercount. */
function measureInlineHorizontalMargins(line: Element): number {
  if (line.childElementCount === 0) return 0;
  let margins = 0;
  for (const child of line.querySelectorAll("*")) {
    const style = getComputedStyle(child);
    const left = Number.parseFloat(style.marginLeft);
    const right = Number.parseFloat(style.marginRight);
    if (Number.isFinite(left) && left > 0) margins += left;
    if (Number.isFinite(right) && right > 0) margins += right;
  }
  return margins;
}

/** Natural width of the draft's only line, or Infinity once it spans more than one. */
function measureDraftLineWidth(editor: HTMLElement): number {
  const [line, ...rest] = Array.from(editor.children);
  if (rest.length > 0) return Number.POSITIVE_INFINITY;
  if (!line) return 0;
  // Selecting the paragraph's contents (not the paragraph) measures the inline text and
  // chips, not the block box that always spans the editor's full width.
  const range = document.createRange();
  range.selectNodeContents(line);
  const rect = range.getBoundingClientRect();
  const lineHeight = Number.parseFloat(getComputedStyle(editor).lineHeight);
  if (Number.isFinite(lineHeight) && rect.height > lineHeight * 1.5) {
    return Number.POSITIVE_INFINITY;
  }
  return rect.width + measureInlineHorizontalMargins(line);
}

/** Inner content width of the editor (excludes classic scrollbars and horizontal padding). */
function measureEditorContentWidth(editor: HTMLElement): number {
  const clientWidth = editor.clientWidth;
  const baseWidth = clientWidth > 0 ? clientWidth : editor.getBoundingClientRect().width;
  const style = getComputedStyle(editor);
  const padLeft = Number.parseFloat(style.paddingLeft);
  const padRight = Number.parseFloat(style.paddingRight);
  const padding =
    (Number.isFinite(padLeft) ? padLeft : 0) + (Number.isFinite(padRight) ? padRight : 0);
  return Math.max(0, baseWidth - padding);
}

export function useComposerSingleRow(input: {
  formRef: RefObject<HTMLFormElement | null>;
  eligible: boolean;
  prompt: string;
}): boolean {
  const { formRef, eligible, prompt } = input;
  const [fits, setFits] = useState(true);
  const singleRow = eligible && fits;
  // Surface width minus editor content width while the row shows: controls + gutters beside the slot.
  const rowChromeWidthRef = useRef<number | null>(null);
  const lastOverflowRef = useRef<{ readonly prompt: string; readonly surfaceWidth: number } | null>(
    null,
  );
  const oscillationRef = useRef<ComposerSingleRowOscillationState>(
    createComposerSingleRowOscillationState(prompt),
  );
  const latestStateRef = useRef({ prompt, fits, singleRow });
  const syncRef = useRef<() => void>(() => undefined);

  useLayoutEffect(() => {
    latestStateRef.current = { prompt, fits, singleRow };
  }, [fits, prompt, singleRow]);

  // Keep a single persistent ResizeObserver across keystrokes instead of disconnecting
  // and reconstructing the observer on every typed character.
  useLayoutEffect(() => {
    if (!eligible) {
      lastOverflowRef.current = null;
      oscillationRef.current = createComposerSingleRowOscillationState(
        latestStateRef.current.prompt,
      );
      syncRef.current = () => undefined;
      return;
    }
    const editor = formRef.current?.querySelector<HTMLElement>(EDITOR_SELECTOR);
    const surface = editor?.closest<HTMLElement>(SURFACE_SELECTOR);
    if (!editor || !surface) {
      syncRef.current = () => undefined;
      return;
    }
    const sync = () => {
      const {
        prompt: currentPrompt,
        fits: currentFits,
        singleRow: currentSingleRow,
      } = latestStateRef.current;
      // Fast path: once latched in multi-line mode on a prompt with a newline, avoid
      // synchronous DOM layout reads until the newline is removed or the container widens.
      if (!currentSingleRow && currentPrompt.includes("\n")) {
        return;
      }
      // Fractional widths: rounded clientWidth would leave a sub-pixel band where the row
      // wraps while the block measures the same line as fitting.
      const surfaceWidth = surface.getBoundingClientRect().width;
      const editorWidth = measureEditorContentWidth(editor);
      // Dictation and hidden panes have no measurable editor slot. Preserve the last
      // visible layout until ResizeObserver sees the editor again.
      if (surfaceWidth <= 0 || editorWidth <= 0) return;
      if (currentSingleRow) {
        rowChromeWidthRef.current = surfaceWidth - editorWidth;
      }
      const rowChromeWidth =
        rowChromeWidthRef.current ?? surfaceWidth * UNMEASURED_ROW_CHROME_SHARE;
      const slotWidth = surfaceWidth - rowChromeWidth;
      const lineWidth = currentPrompt.includes("\n")
        ? Number.POSITIVE_INFINITY
        : measureDraftLineWidth(editor);
      const decision = resolveComposerSingleRowDecision({
        prompt: currentPrompt,
        singleRow: currentSingleRow,
        surfaceWidth,
        slotWidth,
        lineWidth,
        lastOverflow: lastOverflowRef.current,
      });
      const guarded = applyComposerSingleRowOscillationGuard({
        state: oscillationRef.current,
        prompt: currentPrompt,
        currentFits,
        proposedFits: decision.fits,
        nowMs: performance.now(),
      });
      oscillationRef.current = guarded.nextState;
      lastOverflowRef.current = guarded.nextState.latchedBlock
        ? { prompt: currentPrompt, surfaceWidth }
        : decision.nextLastOverflow;
      setFits((current) => (current === guarded.fits ? current : guarded.fits));
    };
    syncRef.current = sync;
    sync();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(sync);
    observer.observe(editor);
    observer.observe(surface);
    return () => {
      observer.disconnect();
      syncRef.current = () => undefined;
    };
  }, [eligible, formRef]);

  useLayoutEffect(() => {
    if (!eligible) return;
    syncRef.current();
  }, [eligible, prompt]);

  return singleRow;
}
