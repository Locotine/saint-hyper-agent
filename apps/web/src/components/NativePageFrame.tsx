// FILE: NativePageFrame.tsx
// Purpose: Keeps the desktop shell's web view of an HTML preview over this element: same place,
//          hidden while a menu or dialog covers it, gone with the element.
// Layer: Web desktop-bridge component
// Exports: NativePageFrame

import type { DesktopBridge } from "@saint/contracts";
import { useEffect, useRef } from "react";

import { BROWSER_PANEL_BOUNDS_SYNC_EVENT } from "~/lib/browserPanelBoundsSync";
import { readDesktopZoomFactor, subscribeDesktopZoomFactor } from "~/lib/desktopZoom";
import { NATIVE_SURFACE_OCCLUSION_SYNC_EVENT } from "~/lib/nativeSurfaceOcclusion";
import {
  hasNativeBrowserObscuringOverlay,
  isNativeBrowserTransitionSignalTarget,
  VIEWPORT_TRANSITION_PROPERTIES,
} from "~/lib/nativeSurfacePlacement";
import { randomUUID } from "~/lib/utils";
import { resolveBrowserRuntimePresentation } from "./BrowserPanel.logic";

/** A sliding panel is followed until it has stood still for this many frames. */
const STILL_FRAMES = 3;
const FOLLOW_EVENTS = [
  "resize",
  BROWSER_PANEL_BOUNDS_SYNC_EVENT,
  NATIVE_SURFACE_OCCLUSION_SYNC_EVENT,
];
const TRANSITION_EVENTS = ["transitionrun", "transitionend", "transitioncancel"] as const;

export function NativePageFrame(props: {
  src: string;
  title: string;
  pageFrames: NonNullable<DesktopBridge["pageFrames"]>;
}) {
  const { src, pageFrames } = props;
  const elementRef = useRef<HTMLDivElement>(null);
  const followRef = useRef<(() => void) | null>(null);
  const srcRef = useRef(src);

  useEffect(() => {
    const element = elementRef.current;
    if (!element) return;
    const id = randomUUID();
    let sent = "";
    let still = 0;
    let request = 0;
    // One change at a time: the shell must not apply an older place after a newer one.
    let busy = false;
    let closed = false;
    const place = () => {
      if (busy || closed) return;
      const rect = element.getBoundingClientRect();
      const zoom = readDesktopZoomFactor();
      const hidden =
        rect.width <= 0 || rect.height <= 0 || hasNativeBrowserObscuringOverlay(element);
      const { bounds } = resolveBrowserRuntimePresentation({
        native: true,
        floating: false,
        rect: { x: rect.left, y: rect.top, width: rect.width, height: rect.height },
        desktopZoom: zoom,
      });
      const next = { id, url: srcRef.current, bounds: hidden ? null : bounds, zoom };
      const key = JSON.stringify(next);
      if (key === sent) return;
      sent = key;
      still = 0;
      busy = true;
      void pageFrames
        .place(next)
        .catch(() => undefined)
        .then(() => {
          busy = false;
          if (closed) return pageFrames.close({ id });
          return place();
        })
        .catch(() => undefined);
    };
    const tick = () => {
      still += 1;
      place();
      request = still < STILL_FRAMES ? requestAnimationFrame(tick) : 0;
    };
    const follow = () => {
      still = 0;
      if (request === 0) request = requestAnimationFrame(tick);
    };
    const handleTransition = (event: TransitionEvent) => {
      const moves =
        event.propertyName === "" || VIEWPORT_TRANSITION_PROPERTIES.has(event.propertyName);
      if (moves && isNativeBrowserTransitionSignalTarget(event.target, element)) follow();
    };
    followRef.current = follow;
    const observer = new ResizeObserver(follow);
    observer.observe(element);
    const unsubscribeZoom = subscribeDesktopZoomFactor(follow);
    for (const name of FOLLOW_EVENTS) window.addEventListener(name, follow);
    for (const name of TRANSITION_EVENTS) document.addEventListener(name, handleTransition, true);
    follow();
    return () => {
      closed = true;
      followRef.current = null;
      cancelAnimationFrame(request);
      observer.disconnect();
      unsubscribeZoom();
      for (const name of FOLLOW_EVENTS) window.removeEventListener(name, follow);
      for (const name of TRANSITION_EVENTS) {
        document.removeEventListener(name, handleTransition, true);
      }
      if (!busy) void pageFrames.close({ id }).catch(() => undefined);
    };
  }, [pageFrames]);

  // A new address is the same page after the file changed: the frame stays and loads it.
  useEffect(() => {
    srcRef.current = src;
    followRef.current?.();
  }, [src]);

  return (
    <div
      ref={elementRef}
      role="document"
      aria-label={props.title}
      data-page-frame=""
      className="min-h-0 w-full flex-1 bg-white"
    />
  );
}
