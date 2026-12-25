// FILE: ExpandedImageOverlay.tsx
// Purpose: Shared fullscreen image preview overlay. A pinch, Ctrl+wheel or double click zooms the
//          image alone; a zoomed image is dragged around.
// Layer: Chat and composer UI component
// Exports: ExpandedImageOverlay

import { useLayoutEffect, useRef, useState, type PointerEvent } from "react";

import { Button } from "~/components/ui/button";
import { PINCH_ZOOM_ATTRIBUTES, usePinchZoom, type PinchZoomPoint } from "~/hooks/usePinchZoom";
import { ChevronLeftIcon, ChevronRightIcon, XIcon } from "~/lib/icons";
import { notifyNativeSurfaceOcclusionChange } from "~/lib/nativeSurfaceOcclusion";
import { cn } from "~/lib/utils";
import type { ExpandedImagePreview } from "./ExpandedImagePreview";

interface ExpandedImageOverlayProps {
  readonly expandedImage: ExpandedImagePreview | null;
  readonly onClose: () => void;
  readonly onNavigate: (direction: -1 | 1) => void;
}

const MAX_IMAGE_ZOOM = 8;
const DOUBLE_CLICK_ZOOM = 2.5;
const FITTED = { zoom: 1, x: 0, y: 0 };

function ZoomableImage(props: { src: string; name: string; surface: HTMLElement | null }) {
  const [view, setView] = useState(FITTED);
  // Keeps the image's own place while the image itself is moved and scaled.
  const frameRef = useRef<HTMLDivElement>(null);
  const pointersRef = useRef(new Map<number, { x: number; y: number }>());

  // Puts what was under `from` under `to`; the image never leaves the place it had when fitted.
  const moveTo = (nextZoom: (zoom: number) => number, to: PinchZoomPoint, from: PinchZoomPoint) => {
    const frame = frameRef.current?.getBoundingClientRect();
    if (!frame) return;
    const centerX = frame.left + frame.width / 2;
    const centerY = frame.top + frame.height / 2;
    setView((current) => {
      const zoom = Math.min(MAX_IMAGE_ZOOM, Math.max(1, nextZoom(current.zoom)));
      const factor = zoom / current.zoom;
      const limitX = (frame.width * (zoom - 1)) / 2;
      const limitY = (frame.height * (zoom - 1)) / 2;
      const x = to.clientX - centerX - (from.clientX - centerX - current.x) * factor;
      const y = to.clientY - centerY - (from.clientY - centerY - current.y) * factor;
      return {
        zoom,
        x: Math.min(limitX, Math.max(-limitX, x)),
        y: Math.min(limitY, Math.max(-limitY, y)),
      };
    });
  };
  usePinchZoom(props.surface, {
    zoom: view.zoom,
    onZoom: (zoom, center, previousCenter) => moveTo(() => zoom, center, previousCenter),
  });

  const releasePointer = (event: PointerEvent) => pointersRef.current.delete(event.pointerId);
  const drag = (event: PointerEvent) => {
    const last = pointersRef.current.get(event.pointerId);
    if (!last) return;
    pointersRef.current.set(event.pointerId, { x: event.clientX, y: event.clientY });
    // Two fingers are a pinch, which moves the image itself.
    if (pointersRef.current.size > 1) return;
    moveTo((zoom) => zoom, event, { clientX: last.x, clientY: last.y });
  };

  return (
    <div ref={frameRef}>
      <img
        src={props.src}
        alt={props.name}
        className={cn(
          "max-h-[86vh] max-w-[92vw] touch-none select-none rounded-lg border border-[color:var(--color-border)] bg-[var(--color-background-elevated-primary-opaque)] object-contain shadow-2xl",
          view.zoom > 1 ? "cursor-grab active:cursor-grabbing" : "cursor-zoom-in",
        )}
        style={{ transform: `translate(${view.x}px, ${view.y}px) scale(${view.zoom})` }}
        draggable={false}
        onDoubleClick={(event) =>
          moveTo((zoom) => (zoom > 1 ? 1 : DOUBLE_CLICK_ZOOM), event, event)
        }
        onPointerDown={(event) => {
          if (event.button !== 0) return;
          event.currentTarget.setPointerCapture(event.pointerId);
          pointersRef.current.set(event.pointerId, { x: event.clientX, y: event.clientY });
        }}
        onPointerMove={drag}
        onPointerUp={releasePointer}
        onPointerCancel={releasePointer}
      />
    </div>
  );
}

export function ExpandedImageOverlay({
  expandedImage,
  onClose,
  onNavigate,
}: ExpandedImageOverlayProps) {
  const expandedImageItem = expandedImage ? expandedImage.images[expandedImage.index] : null;
  const open = expandedImageItem !== null;
  const [surface, setSurface] = useState<HTMLElement | null>(null);

  useLayoutEffect(() => {
    if (!open) {
      return;
    }

    notifyNativeSurfaceOcclusionChange();
    return notifyNativeSurfaceOcclusionChange;
  }, [open]);

  if (!expandedImage || !expandedImageItem) {
    return null;
  }

  return (
    <div
      ref={setSurface}
      {...PINCH_ZOOM_ATTRIBUTES}
      className="fixed inset-0 z-50 flex touch-none items-center justify-center bg-black/75 pt-[calc(1.5rem+var(--app-safe-area-top))] pr-[calc(1rem+var(--app-safe-area-right))] pb-[calc(1.5rem+var(--app-safe-area-bottom))] pl-[calc(1rem+var(--app-safe-area-left))] [-webkit-app-region:no-drag]"
      role="dialog"
      aria-modal="true"
      aria-label="Expanded image preview"
    >
      <button
        type="button"
        className="absolute inset-0 z-0 cursor-zoom-out"
        aria-label="Close image preview"
        onClick={onClose}
      />
      {expandedImage.images.length > 1 ? (
        <Button
          type="button"
          size="icon"
          variant="ghost"
          className="absolute left-2 top-1/2 z-20 -translate-y-1/2 text-white/90 hover:bg-white/10 hover:text-white sm:left-6"
          aria-label="Previous image"
          onClick={() => onNavigate(-1)}
        >
          <ChevronLeftIcon className="size-5" />
        </Button>
      ) : null}
      <div className="relative isolate z-10 max-h-[92vh] max-w-[92vw]">
        <Button
          type="button"
          size="icon-xs"
          variant="ghost"
          className="absolute right-2 top-2 z-10"
          onClick={onClose}
          aria-label="Close image preview"
        >
          <XIcon />
        </Button>
        <ZoomableImage
          key={`${expandedImage.index}:${expandedImageItem.src}`}
          src={expandedImageItem.src}
          name={expandedImageItem.name}
          surface={surface}
        />
        <p className="mt-2 max-w-[92vw] truncate text-center text-ui leading-snug text-muted-foreground/80">
          {expandedImageItem.name}
          {expandedImage.images.length > 1
            ? ` (${expandedImage.index + 1}/${expandedImage.images.length})`
            : ""}
        </p>
      </div>
      {expandedImage.images.length > 1 ? (
        <Button
          type="button"
          size="icon"
          variant="ghost"
          className="absolute right-2 top-1/2 z-20 -translate-y-1/2 text-white/90 hover:bg-white/10 hover:text-white sm:right-6"
          aria-label="Next image"
          onClick={() => onNavigate(1)}
        >
          <ChevronRightIcon className="size-5" />
        </Button>
      ) : null}
    </div>
  );
}
