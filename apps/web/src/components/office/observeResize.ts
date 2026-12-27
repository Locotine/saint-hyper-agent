import { flushSync } from "react-dom";

/** Calls back within the frame of a resize, before paint, so the page never shows a stale size. */
export function observeResize(
  element: Element,
  callback: (entries: readonly ResizeObserverEntry[]) => void,
): () => void {
  const observer = new ResizeObserver((entries) => flushSync(() => callback(entries)));
  observer.observe(element);
  return () => observer.disconnect();
}
