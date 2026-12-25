// FILE: MermaidDiagram.tsx
// Purpose: Shared Mermaid diagram preview used both for standalone `.mmd`/`.mermaid`
//          files in WorkspaceFilePreview and for fenced ```mermaid blocks in Markdown
//          (local and remote hosts alike).
// Layer: Web diagram preview UI
// Exports: MermaidDiagram, MermaidDiagramProps

import {
  type MouseEvent,
  type ReactNode,
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
} from "react";

import { copyTextToClipboard } from "~/hooks/useCopyToClipboard";
import { PINCH_ZOOM_ATTRIBUTES, usePinchZoom, type PinchZoomPoint } from "~/hooks/usePinchZoom";
import { useTheme } from "~/hooks/useTheme";
import { downloadBlob } from "~/lib/browserDownload";
import {
  CheckIcon,
  CodeIcon,
  CopyIcon,
  DownloadIcon,
  EyeOpenIcon,
  Maximize2,
  MinusIcon,
  PlusIcon,
  RotateCcwIcon,
  TriangleAlertIcon,
} from "~/lib/icons";
import { renderMermaidSvg } from "~/lib/mermaid";
import { usePwaZoomScale } from "~/lib/pwaZoom";
import { cn } from "~/lib/utils";
import { Dialog, DialogHeader, DialogPanel, DialogPopup, DialogTitle } from "./ui/dialog";
import { IconButton } from "./ui/icon-button";

const MIN_ZOOM = 0.25;
const MAX_ZOOM = 6;
const ZOOM_STEP = 0.25;

export interface MermaidDiagramProps {
  readonly code: string;
  /** "file" fills the WorkspaceFilePreview pane; "block" renders compactly inside Markdown. */
  readonly variant: "file" | "block";
  /** Suggested filename (extension is replaced with `.svg`) when downloading the diagram. */
  readonly fileName?: string | undefined;
  /** Highlighted source fallback shown while streaming, on parse errors, or in Code mode. */
  readonly codeFallback?: ReactNode | undefined;
  /** When true (streaming chat reply), defer Mermaid rendering to avoid partial-syntax flicker. */
  readonly isStreaming?: boolean | undefined;
  readonly direction?: "ltr" | undefined;
}

type MermaidRenderState =
  | {
      readonly status: "loading";
      readonly svg: string | null;
      readonly intrinsicWidth: number | null;
      readonly error: null;
    }
  | {
      readonly status: "ready";
      readonly svg: string;
      readonly intrinsicWidth: number | null;
      readonly error: null;
    }
  | {
      readonly status: "error";
      readonly svg: null;
      readonly intrinsicWidth: null;
      readonly error: string;
    };

function clampZoom(next: number): number {
  return Math.min(MAX_ZOOM, Math.max(MIN_ZOOM, Math.round(next * 100) / 100));
}

function readDiagramRect(scroller: HTMLElement | null): DOMRect | undefined {
  return scroller?.querySelector(".mermaid-diagram__canvas > svg")?.getBoundingClientRect();
}

/** Pinch and Ctrl+wheel zoom the diagram in `scroller`, keeping the point under them in place. */
function useDiagramPinchZoom(
  scroller: HTMLElement | null,
  zoom: number,
  setZoom: (zoom: number) => void,
): void {
  const anchorRef = useRef<{ x: number; y: number; center: PinchZoomPoint } | null>(null);
  usePinchZoom(scroller, {
    zoom,
    onZoom: (requested, center, previousCenter) => {
      // Not rounded like the buttons: a slow pinch asks for less than 1% at a time.
      const next = Math.min(MAX_ZOOM, Math.max(MIN_ZOOM, requested));
      const diagram = readDiagramRect(scroller);
      if (next === zoom) return;
      if (diagram && diagram.width > 0 && diagram.height > 0) {
        const { x, y } = anchorRef.current ?? {
          x: (previousCenter.clientX - diagram.left) / diagram.width,
          y: (previousCenter.clientY - diagram.top) / diagram.height,
        };
        anchorRef.current = { x, y, center };
      }
      setZoom(next);
    },
  });

  useLayoutEffect(() => {
    const anchor = anchorRef.current;
    anchorRef.current = null;
    if (!anchor || !scroller) return;
    // A dialog scrolls sideways in its panel and down in the scroll area around it.
    for (const target of [scroller, scroller.closest('[data-slot="scroll-area-viewport"]')]) {
      const diagram = readDiagramRect(scroller);
      if (!target || !diagram) continue;
      target.scrollBy({
        left: diagram.left + anchor.x * diagram.width - anchor.center.clientX,
        top: diagram.top + anchor.y * diagram.height - anchor.center.clientY,
        behavior: "instant",
      });
    }
  }, [scroller, zoom]);
}

function svgDownloadFileName(rawName: string | undefined): string {
  const trimmed = rawName?.trim();
  if (!trimmed) return "diagram.svg";
  const withoutExt = trimmed.replace(/\.(?:mmd|mermaid|svg)$/i, "");
  return `${withoutExt || "diagram"}.svg`;
}

function renderMermaidIntoState(input: {
  readonly code: string;
  readonly theme: "light" | "dark";
  readonly signal: AbortSignal;
  readonly onResult: (next: MermaidRenderState) => void;
}): void {
  void renderMermaidSvg({
    source: input.code,
    theme: input.theme,
    signal: input.signal,
  }).then(
    (rendered) => {
      if (input.signal.aborted) return;
      input.onResult({
        status: "ready",
        svg: rendered.svg,
        intrinsicWidth: rendered.width,
        error: null,
      });
    },
    (error: unknown) => {
      if (input.signal.aborted) return;
      input.onResult({
        status: "error",
        svg: null,
        intrinsicWidth: null,
        error: error instanceof Error ? error.message : "Could not render Mermaid diagram.",
      });
    },
  );
}

export function MermaidDiagram(props: MermaidDiagramProps) {
  const { code, variant, fileName, codeFallback, direction } = props;
  const isStreaming = props.isStreaming ?? false;
  const { resolvedTheme } = useTheme();
  const pwaZoomScale = usePwaZoomScale();
  const [viewMode, setViewMode] = useState<"diagram" | "code">("diagram");
  const [zoom, setZoom] = useState(1);
  const [fullscreenOpen, setFullscreenOpen] = useState(false);
  const [copied, setCopied] = useState(false);
  const [dragging, setDragging] = useState(false);
  const [renderState, setRenderState] = useState<MermaidRenderState>({
    status: "loading",
    svg: null,
    intrinsicWidth: null,
    error: null,
  });

  const copiedTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const viewportRef = useRef<HTMLDivElement>(null);
  const [viewport, setViewport] = useState<HTMLElement | null>(null);
  const [fullscreenPanel, setFullscreenPanel] = useState<HTMLElement | null>(null);
  const attachViewport = useCallback((node: HTMLDivElement | null) => {
    viewportRef.current = node;
    setViewport(node);
  }, []);
  useDiagramPinchZoom(viewport, zoom, setZoom);
  useDiagramPinchZoom(fullscreenPanel, zoom, setZoom);
  const panOriginRef = useRef<{
    clientX: number;
    clientY: number;
    scrollLeft: number;
    scrollTop: number;
  } | null>(null);

  const shouldRenderDiagram = !isStreaming && (variant === "file" || viewMode === "diagram");

  useEffect(() => {
    if (!shouldRenderDiagram) {
      return;
    }
    const abortController = new AbortController();
    setRenderState((current) => ({
      status: "loading",
      svg: current.status === "ready" ? current.svg : null,
      intrinsicWidth: current.status === "ready" ? current.intrinsicWidth : null,
      error: null,
    }));
    renderMermaidIntoState({
      code,
      theme: resolvedTheme,
      signal: abortController.signal,
      onResult: setRenderState,
    });
    return () => {
      abortController.abort();
    };
  }, [code, resolvedTheme, shouldRenderDiagram]);

  useEffect(
    () => () => {
      if (copiedTimerRef.current !== null) {
        clearTimeout(copiedTimerRef.current);
        copiedTimerRef.current = null;
      }
    },
    [],
  );

  const handleCopy = () => {
    void copyTextToClipboard(code)
      .then(() => {
        if (copiedTimerRef.current !== null) {
          clearTimeout(copiedTimerRef.current);
        }
        setCopied(true);
        copiedTimerRef.current = setTimeout(() => {
          setCopied(false);
          copiedTimerRef.current = null;
        }, 1200);
      })
      .catch(() => undefined);
  };

  const handleDownloadSvg = () => {
    if (!renderState.svg) return;
    downloadBlob(
      new Blob([renderState.svg], { type: "image/svg+xml;charset=utf-8" }),
      svgDownloadFileName(fileName),
    );
  };

  const zoomOut = () => setZoom((current) => clampZoom(current - ZOOM_STEP));
  const zoomIn = () => setZoom((current) => clampZoom(current + ZOOM_STEP));
  const resetZoom = () => setZoom(1);

  const handlePanMouseDown = (event: MouseEvent<HTMLDivElement>) => {
    if (event.button !== 0) return;
    const viewport = viewportRef.current;
    if (!viewport) return;
    const canScroll =
      viewport.scrollWidth > viewport.clientWidth || viewport.scrollHeight > viewport.clientHeight;
    if (!canScroll) return;
    event.preventDefault();
    panOriginRef.current = {
      clientX: event.clientX,
      clientY: event.clientY,
      scrollLeft: viewport.scrollLeft,
      scrollTop: viewport.scrollTop,
    };
    setDragging(true);
  };

  const handlePanMouseMove = (event: MouseEvent<HTMLDivElement>) => {
    const origin = panOriginRef.current;
    const viewport = viewportRef.current;
    if (!origin || !viewport) return;
    viewport.scrollLeft = origin.scrollLeft - (event.clientX - origin.clientX);
    viewport.scrollTop = origin.scrollTop - (event.clientY - origin.clientY);
  };

  const stopPanning = () => {
    if (panOriginRef.current === null) return;
    panOriginRef.current = null;
    setDragging(false);
  };

  const effectiveZoom = clampZoom(zoom * pwaZoomScale);
  const zoomPercent = `${Math.round(effectiveZoom * 100)}%`;

  if (variant === "block" && isStreaming) {
    return (
      <div className="chat-markdown-codeblock" data-mermaid-streaming="true" dir={direction}>
        <div className="chat-markdown-codeblock__header">
          <span className="chat-markdown-codeblock__lang">mermaid</span>
        </div>
        {codeFallback ?? (
          <pre>
            <code>{code}</code>
          </pre>
        )}
      </div>
    );
  }

  const diagramCanvas = (
    <div
      ref={attachViewport}
      {...PINCH_ZOOM_ATTRIBUTES}
      className={cn(
        "mermaid-diagram__viewport min-w-0 overflow-auto",
        variant === "file" ? "min-h-0 flex-1 p-6" : "max-h-[34rem] p-4",
        dragging ? "cursor-grabbing select-none" : "cursor-grab",
      )}
      onMouseDown={handlePanMouseDown}
      onMouseMove={handlePanMouseMove}
      onMouseUp={stopPanning}
      onMouseLeave={stopPanning}
    >
      {renderState.status === "error" ? (
        <div className="space-y-3" onMouseDown={(event) => event.stopPropagation()}>
          <div
            role="alert"
            className="flex items-start gap-2 rounded-lg border border-destructive/25 bg-destructive/5 px-3 py-2 text-ui-sm text-destructive"
          >
            <TriangleAlertIcon className="mt-0.5 size-4 shrink-0" aria-hidden="true" />
            <div className="min-w-0 flex-1 space-y-0.5">
              <p className="font-medium">Could not render Mermaid diagram</p>
              <p className="break-words text-ui-xs opacity-90">{renderState.error}</p>
            </div>
          </div>
          {codeFallback ?? (
            <pre className="overflow-x-auto rounded-lg border border-border/60 bg-background/60 p-3 font-mono text-ui-sm text-foreground">
              <code>{code}</code>
            </pre>
          )}
        </div>
      ) : renderState.svg ? (
        <div
          className="mermaid-diagram__canvas mx-auto flex min-h-full items-center justify-center"
          style={
            renderState.intrinsicWidth !== null
              ? // Always from the fitted size, so zooming in never jumps.
                { width: `calc(min(100%, ${renderState.intrinsicWidth}px) * ${effectiveZoom})` }
              : { width: `${Math.round(effectiveZoom * 100)}%` }
          }
          // Sanitized through DOMParser + XMLSerializer in `sanitizeMermaidSvg`.
          dangerouslySetInnerHTML={{ __html: renderState.svg }}
        />
      ) : (
        <div
          role="status"
          className="flex min-h-24 items-center justify-center text-ui-sm text-muted-foreground"
        >
          Rendering diagram…
        </div>
      )}
    </div>
  );

  if (variant === "file") {
    return (
      <div
        className="mermaid-diagram mermaid-diagram--file flex min-h-0 flex-1 flex-col"
        data-mermaid-view="file"
      >
        <div className="flex shrink-0 items-center justify-between gap-2 border-b border-border/50 px-3 py-1.5">
          <span className="text-ui-xs font-medium text-muted-foreground">Mermaid diagram</span>
          <div className="flex items-center gap-1">
            <IconButton
              onClick={zoomOut}
              disabled={zoom <= MIN_ZOOM}
              title="Zoom out"
              label="Zoom out"
              size="icon-xs"
              variant="ghost"
            >
              <MinusIcon className="size-3.5" />
            </IconButton>
            <button
              type="button"
              onClick={resetZoom}
              title="Reset zoom"
              className="min-w-11 cursor-pointer rounded-md px-1.5 py-0.5 text-center font-mono text-ui-xs text-muted-foreground hover:bg-foreground/6 hover:text-foreground"
            >
              {zoomPercent}
            </button>
            <IconButton
              onClick={zoomIn}
              disabled={zoom >= MAX_ZOOM}
              title="Zoom in"
              label="Zoom in"
              size="icon-xs"
              variant="ghost"
            >
              <PlusIcon className="size-3.5" />
            </IconButton>
            {zoom !== 1 ? (
              <IconButton
                onClick={resetZoom}
                title="Reset zoom"
                label="Reset zoom"
                size="icon-xs"
                variant="ghost"
              >
                <RotateCcwIcon className="size-3.5" />
              </IconButton>
            ) : null}
            <IconButton
              onClick={handleDownloadSvg}
              disabled={!renderState.svg}
              title="Download SVG"
              label="Download SVG"
              size="icon-xs"
              variant="ghost"
            >
              <DownloadIcon className="size-3.5" />
            </IconButton>
            <IconButton
              onClick={() => setFullscreenOpen(true)}
              disabled={!renderState.svg}
              title="Fullscreen diagram"
              label="Fullscreen diagram"
              size="icon-xs"
              variant="ghost"
            >
              <Maximize2 className="size-3.5" />
            </IconButton>
          </div>
        </div>
        {diagramCanvas}
        <Dialog open={fullscreenOpen} onOpenChange={setFullscreenOpen}>
          <DialogPopup className="max-w-5xl">
            <DialogHeader className="flex-row items-center justify-between gap-2">
              <DialogTitle>Mermaid diagram</DialogTitle>
              <div className="flex items-center gap-1 pr-6">
                <IconButton
                  onClick={zoomOut}
                  disabled={zoom <= MIN_ZOOM}
                  title="Zoom out"
                  label="Zoom out"
                  size="icon-xs"
                  variant="ghost"
                >
                  <MinusIcon className="size-3.5" />
                </IconButton>
                <button
                  type="button"
                  onClick={resetZoom}
                  title="Reset zoom"
                  className="min-w-11 cursor-pointer rounded-md px-1.5 py-0.5 text-center font-mono text-ui-xs text-muted-foreground hover:bg-foreground/6 hover:text-foreground"
                >
                  {zoomPercent}
                </button>
                <IconButton
                  onClick={zoomIn}
                  disabled={zoom >= MAX_ZOOM}
                  title="Zoom in"
                  label="Zoom in"
                  size="icon-xs"
                  variant="ghost"
                >
                  <PlusIcon className="size-3.5" />
                </IconButton>
                <IconButton
                  onClick={handleDownloadSvg}
                  disabled={!renderState.svg}
                  title="Download SVG"
                  label="Download SVG"
                  size="icon-xs"
                  variant="ghost"
                >
                  <DownloadIcon className="size-3.5" />
                </IconButton>
              </div>
            </DialogHeader>
            <DialogPanel
              ref={setFullscreenPanel}
              {...PINCH_ZOOM_ATTRIBUTES}
              className="mermaid-diagram__viewport min-h-[60vh] overflow-auto"
            >
              {renderState.svg ? (
                <div
                  className="mermaid-diagram__canvas mx-auto flex min-h-full items-center justify-center p-4"
                  style={
                    renderState.intrinsicWidth !== null
                      ? { width: `${Math.round(renderState.intrinsicWidth * effectiveZoom)}px` }
                      : { width: `${Math.round(effectiveZoom * 100)}%` }
                  }
                  dangerouslySetInnerHTML={{ __html: renderState.svg }}
                />
              ) : null}
            </DialogPanel>
          </DialogPopup>
        </Dialog>
      </div>
    );
  }

  return (
    <div className="chat-markdown-codeblock mermaid-diagram mermaid-diagram--block" dir={direction}>
      <div className="chat-markdown-codeblock__header">
        <span className="chat-markdown-codeblock__lang">mermaid</span>
        <div className="chat-markdown-codeblock__actions">
          {viewMode === "diagram" && renderState.svg ? (
            <>
              <IconButton
                className="chat-markdown-codeblock__action"
                onClick={zoomOut}
                disabled={zoom <= MIN_ZOOM}
                title="Zoom out"
                label="Zoom out"
                size="icon-xs"
                variant="ghost"
              >
                <MinusIcon className="size-3" />
              </IconButton>
              <button
                type="button"
                onClick={resetZoom}
                title="Reset zoom"
                className="cursor-pointer rounded px-1 font-mono text-ui-xs text-muted-foreground hover:bg-foreground/6 hover:text-foreground"
              >
                {zoomPercent}
              </button>
              <IconButton
                className="chat-markdown-codeblock__action"
                onClick={zoomIn}
                disabled={zoom >= MAX_ZOOM}
                title="Zoom in"
                label="Zoom in"
                size="icon-xs"
                variant="ghost"
              >
                <PlusIcon className="size-3" />
              </IconButton>
              <IconButton
                className="chat-markdown-codeblock__action"
                onClick={handleDownloadSvg}
                title="Download SVG"
                label="Download SVG"
                size="icon-xs"
                variant="ghost"
              >
                <DownloadIcon className="size-3" />
              </IconButton>
              <IconButton
                className="chat-markdown-codeblock__action"
                onClick={() => setFullscreenOpen(true)}
                title="Fullscreen diagram"
                label="Fullscreen diagram"
                size="icon-xs"
                variant="ghost"
              >
                <Maximize2 className="size-3" />
              </IconButton>
            </>
          ) : null}
          <IconButton
            className="chat-markdown-codeblock__action"
            onClick={() => setViewMode((current) => (current === "diagram" ? "code" : "diagram"))}
            title={viewMode === "diagram" ? "Show Mermaid source" : "Show rendered diagram"}
            label={viewMode === "diagram" ? "Show Mermaid source" : "Show rendered diagram"}
            aria-pressed={viewMode === "code"}
            data-active={viewMode === "code" ? "true" : "false"}
            size="icon-xs"
            variant="ghost"
          >
            {viewMode === "diagram" ? (
              <CodeIcon className="size-3" />
            ) : (
              <EyeOpenIcon className="size-3" />
            )}
          </IconButton>
          <IconButton
            className="chat-markdown-codeblock__action"
            onClick={handleCopy}
            title={copied ? "Copied" : "Copy code"}
            label={copied ? "Copied" : "Copy code"}
            size="icon-xs"
            variant="ghost"
          >
            {copied ? <CheckIcon className="size-3" /> : <CopyIcon className="size-3" />}
          </IconButton>
        </div>
      </div>
      {viewMode === "code"
        ? (codeFallback ?? (
            <pre>
              <code>{code}</code>
            </pre>
          ))
        : diagramCanvas}
      <Dialog open={fullscreenOpen} onOpenChange={setFullscreenOpen}>
        <DialogPopup className="max-w-5xl">
          <DialogHeader className="flex-row items-center justify-between gap-2">
            <DialogTitle>Mermaid diagram</DialogTitle>
            <div className="flex items-center gap-1 pr-6">
              <IconButton
                onClick={zoomOut}
                disabled={zoom <= MIN_ZOOM}
                title="Zoom out"
                label="Zoom out"
                size="icon-xs"
                variant="ghost"
              >
                <MinusIcon className="size-3.5" />
              </IconButton>
              <button
                type="button"
                onClick={resetZoom}
                title="Reset zoom"
                className="min-w-11 cursor-pointer rounded-md px-1.5 py-0.5 text-center font-mono text-ui-xs text-muted-foreground hover:bg-foreground/6 hover:text-foreground"
              >
                {zoomPercent}
              </button>
              <IconButton
                onClick={zoomIn}
                disabled={zoom >= MAX_ZOOM}
                title="Zoom in"
                label="Zoom in"
                size="icon-xs"
                variant="ghost"
              >
                <PlusIcon className="size-3.5" />
              </IconButton>
              <IconButton
                onClick={handleDownloadSvg}
                disabled={!renderState.svg}
                title="Download SVG"
                label="Download SVG"
                size="icon-xs"
                variant="ghost"
              >
                <DownloadIcon className="size-3.5" />
              </IconButton>
            </div>
          </DialogHeader>
          <DialogPanel
            ref={setFullscreenPanel}
            {...PINCH_ZOOM_ATTRIBUTES}
            className="mermaid-diagram__viewport min-h-[60vh] overflow-auto"
          >
            {renderState.svg ? (
              <div
                className="mermaid-diagram__canvas mx-auto flex min-h-full items-center justify-center p-4"
                style={
                  renderState.intrinsicWidth !== null
                    ? { width: `${Math.round(renderState.intrinsicWidth * effectiveZoom)}px` }
                    : { width: `${Math.round(effectiveZoom * 100)}%` }
                }
                dangerouslySetInnerHTML={{ __html: renderState.svg }}
              />
            ) : null}
          </DialogPanel>
        </DialogPopup>
      </Dialog>
    </div>
  );
}
