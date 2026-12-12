// FILE: central-icons.tsx
// Purpose: Resolve and render Central icon SVGs synchronously via in-memory
//          `data:image/svg+xml` CSS masks so icons never flicker or disappear
//          on Windows WebView2 (`WebResourceRequested` / Blink cache drops).
// Layer: web UI utility
// Exports: CentralIcon, getCentralIconUrl, getCentralIconMaskUrl,
//          createCentralIconElement, createCentralIconComponent
// Depends on: centralIconsManifest.generated.ts and app className utilities.

import { forwardRef, type CSSProperties, type HTMLAttributes, type ReactElement } from "react";
import {
  CENTRAL_ICON_STANDARD_SVG_CLOSE,
  CENTRAL_ICON_STANDARD_SVG_OPEN,
  CENTRAL_ICON_SVG_PAYLOADS,
} from "./centralIconsManifest.generated";
import { cn } from "./utils";

// Central icons ship in two visual sets: the default "reversed" outline set
// and a solid "fill" set. Rendering (CSS mask + bg-current) is identical for
// both, so a fill asset paints as a solid glyph and an outline asset as stroked.
const CENTRAL_ICON_BASE_PATHS = {
  reversed: "/central-icons-reversed",
  fill: "/central-icons-fill",
} as const;
export type CentralIconVariant = keyof typeof CENTRAL_ICON_BASE_PATHS;
const DEFAULT_CENTRAL_ICON_VARIANT: CentralIconVariant = "reversed";
const SVG_SUFFIX = ".svg";
const CENTRAL_ICON_NAME_PATTERN = /^[a-z0-9][a-z0-9-]*$/;

const DATA_URI_CACHE = new Map<string, string>();

export type CentralIconProps = Omit<HTMLAttributes<HTMLSpanElement>, "children"> & {
  name: string;
  label?: string | undefined;
  variant?: CentralIconVariant | undefined;
};

function normalizeCentralIconName(name: string): string | null {
  // Defensive: a non-string name (stale HMR module state, or a dynamic call site handing
  // through bad data) must degrade to "no icon" with a loud diagnostic instead of taking
  // down the whole tree with `name.endsWith is not a function`.
  if (typeof name !== "string") {
    console.error("[central-icons] non-string icon name:", name, new Error("caller").stack);
    return null;
  }
  const normalizedName = name.endsWith(SVG_SUFFIX) ? name.slice(0, -SVG_SUFFIX.length) : name;
  return CENTRAL_ICON_NAME_PATTERN.test(normalizedName) ? normalizedName : null;
}

// Builds the canonical public asset URL from the icon basename without allowing path traversal.
export function getCentralIconUrl(
  name: string,
  variant: CentralIconVariant = DEFAULT_CENTRAL_ICON_VARIANT,
): string | null {
  const normalizedName = normalizeCentralIconName(name);
  if (!normalizedName) {
    return null;
  }
  return `${CENTRAL_ICON_BASE_PATHS[variant]}/${encodeURIComponent(normalizedName)}${SVG_SUFFIX}`;
}

/**
 * Resolves a synchronous `data:image/svg+xml` URI from the embedded manifest so
 * CSS `mask-image` paints in 0ms with zero network / WebView2 custom-scheme
 * round-trips. Falls back to the static asset URL only if an unlisted custom
 * icon name is requested during development.
 */
export function getCentralIconMaskUrl(
  name: string,
  variant: CentralIconVariant = DEFAULT_CENTRAL_ICON_VARIANT,
): string | null {
  const normalizedName = normalizeCentralIconName(name);
  if (!normalizedName) {
    return null;
  }
  const cacheKey = `${variant}:${normalizedName}`;
  const cached = DATA_URI_CACHE.get(cacheKey);
  if (cached !== undefined) {
    return cached;
  }
  const payload = CENTRAL_ICON_SVG_PAYLOADS[variant]?.[normalizedName];
  if (!payload) {
    return `${CENTRAL_ICON_BASE_PATHS[variant]}/${encodeURIComponent(normalizedName)}${SVG_SUFFIX}`;
  }
  const fullSvg = payload.startsWith("<svg")
    ? payload
    : `${CENTRAL_ICON_STANDARD_SVG_OPEN}${payload}${CENTRAL_ICON_STANDARD_SVG_CLOSE}`;
  const dataUri = `data:image/svg+xml;charset=utf-8,${encodeURIComponent(fullSvg)}`;
  DATA_URI_CACHE.set(cacheKey, dataUri);
  return dataUri;
}

// Shared base classes so the React component and the imperative DOM helper stay
// pixel-identical (single uniform fill tinted to the current text color).
const CENTRAL_ICON_BASE_CLASS = "inline-block size-4 shrink-0 bg-current";
export const CENTRAL_ICON_SLOT = "central-icon";

// CSS-mask shorthand value that paints the icon as a solid `bg-current` fill.
function centralIconMaskValue(iconUrl: string): string {
  return `url("${iconUrl}") center / contain no-repeat`;
}

/** Mirror Button/Toggle `[&_svg:*]` child rules for masked Central icons. */
export function extendButtonIconChildSelectors(className: string): string {
  let result = className;

  result = result.replace(
    /\[&_svg:not\(\[class\*='opacity-'\]\)\]:([^\s"']+)/g,
    (match, util) =>
      `${match} [&_[data-slot=${CENTRAL_ICON_SLOT}]:not([class*='opacity-'])]:${util}`,
  );

  result = result.replace(
    /((?:sm:|not-in-data-\[slot=input-group\]:)?\[&_svg:not\(\[class\*='size-'\]\)\]:[^\s"']+)/g,
    (match) => {
      const central = match.replace("[&_svg:not", `[&_[data-slot=${CENTRAL_ICON_SLOT}]:not`);
      return `${match} ${central}`;
    },
  );

  result = result.replace(
    /\[&_svg\]:([a-z0-9\-/[\].]+)/g,
    (_match, util) => `[&_svg,&_[data-slot=${CENTRAL_ICON_SLOT}]]:${util}`,
  );

  return result;
}

export const CentralIcon = forwardRef<HTMLSpanElement, CentralIconProps>(function CentralIcon(
  { name, label, variant, className, style, ...props },
  ref,
) {
  const assetUrl = getCentralIconUrl(name, variant);
  const maskUrl = getCentralIconMaskUrl(name, variant);

  if (!assetUrl || !maskUrl) {
    return null;
  }

  const maskValue = centralIconMaskValue(maskUrl);
  const maskStyle = {
    WebkitMask: maskValue,
    mask: maskValue,
    ...style,
  } satisfies CSSProperties;

  return (
    <span
      {...props}
      ref={ref}
      role={label ? "img" : undefined}
      aria-label={label}
      aria-hidden={label ? undefined : true}
      data-slot={CENTRAL_ICON_SLOT}
      data-icon-src={assetUrl}
      className={cn(CENTRAL_ICON_BASE_CLASS, className)}
      style={maskStyle}
    />
  );
});

// Adapts a Central icon name to the `ComponentType<{ className?: string }>` shape
// expected by icon-prop APIs (SidebarIconButton, menu action descriptors, …) so
// Central glyphs can drop in wherever a react-icons/lucide component was used.
export function createCentralIconComponent(
  name: string,
  variant?: CentralIconVariant,
): (props: { className?: string }) => ReactElement {
  function CentralIconGlyph({ className }: { className?: string }) {
    return <CentralIcon name={name} variant={variant} className={className} />;
  }
  CentralIconGlyph.displayName = `CentralIconGlyph(${name})`;
  return CentralIconGlyph;
}

// Imperative twin of `CentralIcon` for non-React surfaces such as the Lexical
// composer chips that build their DOM by hand. Returns null when the name is
// invalid so callers can fall back to a static glyph.
export function createCentralIconElement(
  name: string,
  className?: string,
  variant?: CentralIconVariant,
): HTMLSpanElement | null {
  const assetUrl = getCentralIconUrl(name, variant);
  const maskUrl = getCentralIconMaskUrl(name, variant);
  if (!assetUrl || !maskUrl) {
    return null;
  }

  const span = document.createElement("span");
  span.setAttribute("aria-hidden", "true");
  span.dataset.slot = CENTRAL_ICON_SLOT;
  span.dataset.iconSrc = assetUrl;
  span.className = cn(CENTRAL_ICON_BASE_CLASS, className);
  const maskValue = centralIconMaskValue(maskUrl);
  span.style.setProperty("-webkit-mask", maskValue);
  span.style.setProperty("mask", maskValue);
  return span;
}
