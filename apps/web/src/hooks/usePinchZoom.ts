// FILE: usePinchZoom.ts
// Purpose: Pinch zoom for one element (an image, a diagram) instead of the whole app: two fingers
//          on a touch screen, and a trackpad pinch or Ctrl+wheel on a desktop. The element must
//          carry PINCH_ZOOM_ATTRIBUTES, so the app-wide text zoom leaves the gesture alone.
// Layer: Web hook
// Exports: usePinchZoom, PINCH_ZOOM_ATTRIBUTES, PinchZoomPoint

import { useEffect, useEffectEvent } from "react";

import { computePinchDistance } from "~/lib/pwaZoom";

/** Read by `pwaSafeArea.ts`. */
export const PINCH_ZOOM_ATTRIBUTES = { "data-allow-pinch-zoom": "true" } as const;

export interface PinchZoomPoint {
  readonly clientX: number;
  readonly clientY: number;
}

function centerOf(first: PinchZoomPoint, second: PinchZoomPoint): PinchZoomPoint {
  return {
    clientX: (first.clientX + second.clientX) / 2,
    clientY: (first.clientY + second.clientY) / 2,
  };
}

export function usePinchZoom(
  element: HTMLElement | null,
  options: {
    readonly zoom: number;
    /** `previousCenter` is where the fingers were before, so the content can follow them. */
    readonly onZoom: (zoom: number, center: PinchZoomPoint, previousCenter: PinchZoomPoint) => void;
    /** The zoom one wheel or trackpad event leads to; a smooth one by default. */
    readonly wheelZoom?: (zoom: number, deltaY: number) => number;
  },
): void {
  const readZoom = useEffectEvent(() => options.zoom);
  const onZoom = useEffectEvent(options.onZoom);
  const wheelZoom = useEffectEvent((zoom: number, deltaY: number) =>
    options.wheelZoom ? options.wheelZoom(zoom, deltaY) : zoom * Math.exp(-deltaY * 0.004),
  );

  useEffect(() => {
    if (!element) return;
    let pinch: { distance: number; zoom: number; center: PinchZoomPoint } | null = null;
    let gestureZoom: number | null = null;

    const startPinch = (event: TouchEvent) => {
      const [first, second] = event.touches;
      if (event.touches.length !== 2 || !first || !second) {
        pinch = null;
        return;
      }
      if (event.cancelable) event.preventDefault();
      const distance = computePinchDistance(first, second);
      pinch = distance > 0 ? { distance, zoom: readZoom(), center: centerOf(first, second) } : null;
    };
    const movePinch = (event: TouchEvent) => {
      const [first, second] = event.touches;
      if (!pinch || !first || !second) return;
      if (event.cancelable) event.preventDefault();
      const center = centerOf(first, second);
      onZoom(
        pinch.zoom * (computePinchDistance(first, second) / pinch.distance),
        center,
        pinch.center,
      );
      pinch.center = center;
    };

    // Safari's own gesture events. On a touch screen they come with the touches above; from a Mac
    // trackpad they come alone.
    const startGesture = (event: Event) => {
      event.preventDefault();
      gestureZoom = pinch ? null : readZoom();
    };
    const changeGesture = (event: Event) => {
      event.preventDefault();
      const { scale, clientX, clientY } = event as Event &
        Partial<PinchZoomPoint & { scale: number }>;
      if (pinch || gestureZoom === null || !scale) return;
      const center = { clientX: clientX ?? 0, clientY: clientY ?? 0 };
      onZoom(gestureZoom * scale, center, center);
    };
    const endGesture = (event: Event) => {
      event.preventDefault();
      gestureZoom = null;
    };
    const wheel = (event: WheelEvent) => {
      if (!event.ctrlKey && !event.metaKey) return;
      event.preventDefault();
      onZoom(wheelZoom(readZoom(), event.deltaY), event, event);
    };

    const active = { passive: false };
    element.addEventListener("touchstart", startPinch, active);
    element.addEventListener("touchmove", movePinch, active);
    element.addEventListener("touchend", startPinch, active);
    element.addEventListener("touchcancel", startPinch, active);
    element.addEventListener("gesturestart", startGesture, active);
    element.addEventListener("gesturechange", changeGesture, active);
    element.addEventListener("gestureend", endGesture, active);
    element.addEventListener("wheel", wheel, active);
    return () => {
      element.removeEventListener("touchstart", startPinch);
      element.removeEventListener("touchmove", movePinch);
      element.removeEventListener("touchend", startPinch);
      element.removeEventListener("touchcancel", startPinch);
      element.removeEventListener("gesturestart", startGesture);
      element.removeEventListener("gesturechange", changeGesture);
      element.removeEventListener("gestureend", endGesture);
      element.removeEventListener("wheel", wheel);
    };
  }, [element]);
}
