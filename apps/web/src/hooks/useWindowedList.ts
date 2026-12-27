// FILE: useWindowedList.ts
// Purpose: Says which slots of a long list are near the viewport, so the rest can stay empty boxes
//          of the same size. Slots keep their own size; nothing here measures or moves the scroll.
// Layer: Web hook
// Exports: useWindowedList, WindowedList

import { useCallback, useRef, useState, type SyntheticEvent } from "react";

import { setsEqual, useStableValue } from "./useStableValue";

/** Shorter lists mount whole. */
const WINDOW_THRESHOLD = 48;

function slotKey(event: SyntheticEvent): string | null {
  return event.target instanceof Element
    ? (event.target.closest<HTMLElement>("[data-window-key]")?.dataset.windowKey ?? null)
    : null;
}

/**
 * Give every slot `slotRef` and `data-window-key={key}`, spread `handlers` on their container, and
 * render a slot's content only while `mounted` is null or has its key. The slot holding focus or
 * being dragged stays mounted wherever the list scrolls.
 *
 * Vertical lists scroll in the nearest scroll area; horizontal slots sit directly in their scroller.
 */
export function useWindowedList(
  keys: readonly string[],
  axis: "horizontal" | "vertical" = "vertical",
) {
  const windowed = keys.length > WINDOW_THRESHOLD && typeof IntersectionObserver !== "undefined";
  const [nearby, setNearby] = useState<ReadonlySet<string> | null>(null);
  const [focusedKey, setFocusedKey] = useState<string | null>(null);
  const [draggedKey, setDraggedKey] = useState<string | null>(null);
  const observerRef = useRef<IntersectionObserver | null>(null);
  const slotsRef = useRef(new Set<Element>());
  const visibleRef = useRef(new Set<string>());

  const observe = useCallback(
    (slot: HTMLElement | null) => {
      if (!slot) return;
      if (!observerRef.current) {
        const horizontal = axis === "horizontal";
        observerRef.current = new IntersectionObserver(
          (changes, observer) => {
            if (observer !== observerRef.current) return;
            for (const change of changes) {
              const key = (change.target as HTMLElement).dataset.windowKey;
              if (!key || !slotsRef.current.has(change.target)) continue;
              if (change.isIntersecting) visibleRef.current.add(key);
              else visibleRef.current.delete(key);
            }
            const next = new Set(visibleRef.current);
            setNearby((previous) => (previous && setsEqual(previous, next) ? previous : next));
          },
          {
            root: horizontal
              ? slot.parentElement
              : slot.closest('[data-slot="scroll-area-viewport"]'),
            rootMargin: horizontal ? "0px 320px" : "400px 0px",
          },
        );
      }
      slotsRef.current.add(slot);
      observerRef.current.observe(slot);
      return () => {
        slotsRef.current.delete(slot);
        visibleRef.current.delete(slot.dataset.windowKey ?? "");
        observerRef.current?.unobserve(slot);
        if (slotsRef.current.size === 0) {
          observerRef.current?.disconnect();
          observerRef.current = null;
        }
      };
    },
    [axis],
  );

  // Until the observer first reports, the top of the list covers the first paint.
  const initialCount = axis === "horizontal" ? 6 : 16;
  const mounted = useStableValue<ReadonlySet<string> | null>(
    windowed
      ? new Set(
          keys.filter(
            (key, index) =>
              (nearby?.has(key) ?? index < initialCount) ||
              key === focusedKey ||
              key === draggedKey,
          ),
        )
      : null,
    (previous, next) => previous !== null && next !== null && setsEqual(previous, next),
  );

  return {
    mounted,
    slotRef: windowed ? observe : undefined,
    handlers: windowed
      ? {
          onFocusCapture: (event: SyntheticEvent) => setFocusedKey(slotKey(event)),
          onBlurCapture: (event: SyntheticEvent) => {
            // Switching to another window blurs the row but leaves it the active element.
            if (document.activeElement !== event.target) setFocusedKey(null);
          },
          onDragStartCapture: (event: SyntheticEvent) => setDraggedKey(slotKey(event)),
          onDragEndCapture: () => setDraggedKey(null),
        }
      : {},
  };
}

export type WindowedList = ReturnType<typeof useWindowedList>;
