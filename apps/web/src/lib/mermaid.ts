// FILE: mermaid.ts
// Purpose: Lazy-loaded, serialized, cached, and strictly sanitized Mermaid SVG renderer.
//          Keeps Mermaid (~2 MB) out of initial app bundles and defends against XSS from
//          untrusted local or remote workspace files.
// Layer: Web diagram rendering utility
// Exports: MAX_MERMAID_SOURCE_CHARS, isMermaidLanguage, sanitizeMermaidSvg,
//          renderMermaidSvg, resetMermaidCacheForTests

import { fnv1a32 } from "./diffRendering";
import { LRUCache } from "./lruCache";

export const MAX_MERMAID_SOURCE_CHARS = 100_000;

const MERMAID_CACHE_MAX_ENTRIES = 64;
const MERMAID_CACHE_MAX_BYTES = 16 * 1024 * 1024;

export interface RenderedMermaidSvg {
  readonly svg: string;
  /** Intrinsic diagram width in CSS pixels from `viewBox` or `width`, when available. */
  readonly width: number | null;
}

const svgCache = new LRUCache<RenderedMermaidSvg>(
  MERMAID_CACHE_MAX_ENTRIES,
  MERMAID_CACHE_MAX_BYTES,
);

let renderSequence = 0;
let renderQueue: Promise<void> = Promise.resolve();

type MermaidModule = (typeof import("mermaid"))["default"];
let mermaidPromise: Promise<MermaidModule> | null = null;
let lastInitializedTheme: "light" | "dark" | null = null;

export function isMermaidLanguage(language: string): boolean {
  const normalized = language.trim().toLowerCase();
  return normalized === "mermaid" || normalized === "mmd";
}

const DISALLOWED_SVG_TAGS = new Set([
  "script",
  "iframe",
  "object",
  "embed",
  "link",
  "meta",
  "base",
  "template",
  "noscript",
  "applet",
]);
const URL_ATTR_NAMES = new Set(["href", "xlink:href", "src", "action", "formaction"]);
const UNSAFE_URL_SCHEME_PATTERN = /^(?:javascript|vbscript):|^data:(?:text\/html|image\/svg\+xml)/i;
const UNSAFE_STYLE_PATTERN = /expression\s*\(|javascript\s*:|url\s*\(\s*["']?\s*javascript:/i;

function normalizeAttrProtocolValue(value: string): string {
  // Strip ASCII whitespace and control characters that browsers ignore in URL schemes.
  let out = "";
  for (let index = 0; index < value.length; index += 1) {
    const code = value.charCodeAt(index);
    if (code <= 0x20 || code === 0x7f) continue;
    out += value[index];
  }
  return out;
}

export function extractSvgIntrinsicWidth(svgElement: Element): number | null {
  const viewBox = svgElement.getAttribute("viewBox")?.trim();
  if (viewBox) {
    const parts = viewBox.split(/[\s,]+/).map(Number);
    const width = parts[2];
    if (parts.length === 4 && typeof width === "number" && Number.isFinite(width) && width > 0) {
      return Math.ceil(width);
    }
  }
  const widthAttr = svgElement.getAttribute("width")?.trim();
  if (widthAttr && !widthAttr.endsWith("%")) {
    const parsed = Number.parseFloat(widthAttr);
    if (Number.isFinite(parsed) && parsed > 0) {
      return Math.ceil(parsed);
    }
  }
  const styleAttr = svgElement.getAttribute("style") ?? "";
  const maxWidthMatch = /max-width\s*:\s*([0-9.]+)px/i.exec(styleAttr);
  if (maxWidthMatch?.[1]) {
    const parsed = Number.parseFloat(maxWidthMatch[1]);
    if (Number.isFinite(parsed) && parsed > 0) {
      return Math.ceil(parsed);
    }
  }
  return null;
}

function parseMermaidSvgElement(trimmed: string): Element {
  const parser = new DOMParser();
  const xmlDoc = parser.parseFromString(trimmed, "image/svg+xml");
  if (!xmlDoc.querySelector("parsererror")) {
    const root = xmlDoc.documentElement;
    if (!root || root.localName.toLowerCase() !== "svg") {
      throw new Error("Rendered Mermaid output is not an SVG element.");
    }
    return root;
  }

  // Mermaid renders HTML labels inside `<foreignObject>` and returns the HTML
  // serialization (`innerHTML`), where HTML5 void tags such as `<br>` and HTML
  // named entities such as `&nbsp;` fail strict `image/svg+xml` parsing. Parse
  // via the inert HTML5 parser (which preserves SVG/XHTML foreign-content
  // namespaces and camelCase tag/attribute names) and let XMLSerializer emit
  // well-formed XML after sanitization.
  const htmlDoc = parser.parseFromString(trimmed, "text/html");
  if (htmlDoc.head.children.length > 0 || htmlDoc.body.children.length !== 1) {
    throw new Error("Rendered Mermaid SVG could not be parsed.");
  }
  const svgRoot = htmlDoc.body.firstElementChild;
  if (!svgRoot || svgRoot.localName.toLowerCase() !== "svg") {
    throw new Error("Rendered Mermaid SVG could not be parsed.");
  }
  return svgRoot;
}

function sanitizeMermaidSvgDocument(rawSvg: string): RenderedMermaidSvg {
  const trimmed = rawSvg.trim();
  if (!trimmed) {
    throw new Error("Mermaid produced an empty diagram.");
  }
  const root = parseMermaidSvgElement(trimmed);

  const stack: Element[] = [root];
  while (stack.length > 0) {
    const current = stack.pop()!;
    const children = Array.from(current.children);
    for (const child of children) {
      if (DISALLOWED_SVG_TAGS.has(child.localName.toLowerCase())) {
        child.remove();
      } else {
        stack.push(child);
      }
    }
    for (const attr of Array.from(current.attributes)) {
      const lowerName = attr.name.toLowerCase();
      const lowerLocalName = attr.localName.toLowerCase();
      // HTML5 parsing keeps custom XML prefixes (`x:href`) inside `localName`;
      // inspect the unprefixed tail too so XML serialization cannot revive a
      // prefixed attribute into an executable SVG/XLink attribute (mXSS).
      const colonIndex = lowerName.lastIndexOf(":");
      const unprefixedName = colonIndex >= 0 ? lowerName.slice(colonIndex + 1) : lowerName;
      const removeAttr = () => {
        if (attr.namespaceURI) {
          current.removeAttributeNS(attr.namespaceURI, attr.localName);
        } else {
          current.removeAttribute(attr.name);
        }
      };
      if (
        lowerName.startsWith("on") ||
        lowerLocalName.startsWith("on") ||
        unprefixedName.startsWith("on")
      ) {
        removeAttr();
        continue;
      }
      if (
        URL_ATTR_NAMES.has(lowerName) ||
        URL_ATTR_NAMES.has(lowerLocalName) ||
        URL_ATTR_NAMES.has(unprefixedName)
      ) {
        const normalized = normalizeAttrProtocolValue(attr.value);
        if (UNSAFE_URL_SCHEME_PATTERN.test(normalized)) {
          removeAttr();
        }
        continue;
      }
      if (
        (lowerName === "style" || lowerLocalName === "style" || unprefixedName === "style") &&
        UNSAFE_STYLE_PATTERN.test(attr.value)
      ) {
        removeAttr();
      }
    }
  }

  const width = extractSvgIntrinsicWidth(root);
  return {
    svg: new XMLSerializer().serializeToString(root),
    width,
  };
}

/**
 * Parses a Mermaid-rendered SVG document and strips executable elements, inline
 * event handlers, and unsafe URLs before it is injected into the DOM.
 */
export function sanitizeMermaidSvg(rawSvg: string): string {
  return sanitizeMermaidSvgDocument(rawSvg).svg;
}

function loadMermaid(): Promise<MermaidModule> {
  if (!mermaidPromise) {
    mermaidPromise = import("mermaid")
      .then((module) => module.default)
      .catch((error) => {
        mermaidPromise = null;
        throw error;
      });
  }
  return mermaidPromise;
}

function cleanupOrphanMermaidNode(renderId: string): void {
  if (typeof document === "undefined") return;
  document.getElementById(renderId)?.remove();
  document.getElementById(`d${renderId}`)?.remove();
}

function cacheKeyFor(source: string, theme: "light" | "dark"): string {
  return `${theme}:${fnv1a32(source).toString(36)}:${source.length}:${source}`;
}

function formatMermaidError(error: unknown): string {
  if (error instanceof Error) {
    const message = error.message.trim();
    if (message.length > 0) return message;
  }
  if (typeof error === "string" && error.trim().length > 0) {
    return error.trim();
  }
  return "Could not render Mermaid diagram.";
}

export async function renderMermaidSvg(input: {
  readonly source: string;
  readonly theme: "light" | "dark";
  readonly signal?: AbortSignal | undefined;
}): Promise<RenderedMermaidSvg> {
  const source = input.source.trim();
  if (source.length === 0) {
    throw new Error("Mermaid diagram is empty.");
  }
  if (source.length > MAX_MERMAID_SOURCE_CHARS) {
    throw new Error(
      `Mermaid diagram exceeds the ${MAX_MERMAID_SOURCE_CHARS.toLocaleString()} character limit.`,
    );
  }
  if (input.signal?.aborted) {
    throw new DOMException("Aborted", "AbortError");
  }

  const key = cacheKeyFor(source, input.theme);
  const cached = svgCache.get(key);
  if (cached !== null) {
    return cached;
  }

  // Serialize initialize + render because Mermaid stores theme/security config globally.
  const run = renderQueue.then(async () => {
    if (input.signal?.aborted) {
      throw new DOMException("Aborted", "AbortError");
    }
    const cachedAfterWait = svgCache.get(key);
    if (cachedAfterWait !== null) {
      return cachedAfterWait;
    }

    const mermaid = await loadMermaid();
    if (input.signal?.aborted) {
      throw new DOMException("Aborted", "AbortError");
    }

    if (lastInitializedTheme !== input.theme) {
      mermaid.initialize({
        startOnLoad: false,
        securityLevel: "strict",
        suppressErrorRendering: true,
        theme: input.theme === "dark" ? "dark" : "default",
        fontFamily: "inherit",
      });
      lastInitializedTheme = input.theme;
    }

    renderSequence += 1;
    const renderId = `saint-mermaid-${renderSequence}`;
    try {
      const rendered = await mermaid.render(renderId, source);
      const sanitized = sanitizeMermaidSvgDocument(rendered.svg);
      svgCache.set(key, sanitized, sanitized.svg.length * 2);
      return sanitized;
    } catch (error) {
      throw new Error(formatMermaidError(error), { cause: error });
    } finally {
      cleanupOrphanMermaidNode(renderId);
    }
  });

  // Never let one failed diagram poison subsequent queued renders.
  renderQueue = run.then(
    () => undefined,
    () => undefined,
  );
  return run;
}

/** @internal Clears cached SVGs and theme state between tests. */
export function resetMermaidCacheForTests(): void {
  svgCache.clear();
  lastInitializedTheme = null;
}
