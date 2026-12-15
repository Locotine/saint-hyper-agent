import { useEffect } from "react";
import { resolveTerminalFontFamilyStack, useAppSettings } from "../appSettings";
import { getAppTypographyScale } from "../lib/appTypography";
import { usePwaZoomScale } from "../lib/pwaZoom";

const TERMINAL_FONT_FAMILY_CSS_VARIABLE = "--terminal-font-family";

function scalePx(px: number, zoomScale: number): string {
  if (zoomScale === 1) return `${px}px`;
  return `${Math.round(px * zoomScale * 100) / 100}px`;
}

const TYPOGRAPHY_CSS_VARIABLES = [
  "--app-font-size-base",
  "--app-font-size-ui",
  "--app-font-size-ui-lg",
  "--app-font-size-ui-sm",
  "--app-font-size-ui-xs",
  "--app-font-size-ui-2xs",
  "--app-font-size-ui-meta",
  "--app-font-size-ui-timestamp",
  "--app-font-size-chat",
  "--app-font-size-chat-code",
  "--app-font-size-chat-meta",
  "--app-font-size-chat-tiny",
  "--app-font-size-terminal",
] as const;

export function useAppTypography() {
  const { settings } = useAppSettings();
  const pwaZoomScale = usePwaZoomScale();

  useEffect(() => {
    const scale = getAppTypographyScale(settings.chatFontSizePx);
    const rootStyle = document.documentElement.style;
    const variableValues: Record<(typeof TYPOGRAPHY_CSS_VARIABLES)[number], string> = {
      "--app-font-size-base": scalePx(scale.basePx, pwaZoomScale),
      "--app-font-size-ui": scalePx(scale.uiPx, pwaZoomScale),
      "--app-font-size-ui-lg": scalePx(scale.uiLgPx, pwaZoomScale),
      "--app-font-size-ui-sm": scalePx(scale.uiSmPx, pwaZoomScale),
      "--app-font-size-ui-xs": scalePx(scale.uiXsPx, pwaZoomScale),
      "--app-font-size-ui-2xs": scalePx(scale.ui2XsPx, pwaZoomScale),
      "--app-font-size-ui-meta": scalePx(scale.uiMetaPx, pwaZoomScale),
      "--app-font-size-ui-timestamp": scalePx(scale.uiTimestampPx, pwaZoomScale),
      "--app-font-size-chat": scalePx(scale.chatPx, pwaZoomScale),
      "--app-font-size-chat-code": scalePx(scale.chatCodePx, pwaZoomScale),
      "--app-font-size-chat-meta": scalePx(scale.chatMetaPx, pwaZoomScale),
      "--app-font-size-chat-tiny": scalePx(scale.chatTinyPx, pwaZoomScale),
      "--app-font-size-terminal": scalePx(settings.terminalFontSizePx, pwaZoomScale),
    };

    for (const cssVariable of TYPOGRAPHY_CSS_VARIABLES) {
      rootStyle.setProperty(cssVariable, variableValues[cssVariable]);
    }

    // Terminal font family overrides the bundled default only when a non-default
    // font is chosen; otherwise leave the index.css value in place. The terminal
    // runtime observes inline `style` mutations and re-applies the font live.
    const terminalFontFamilyStack = resolveTerminalFontFamilyStack(settings.terminalFontFamily);
    if (terminalFontFamilyStack) {
      rootStyle.setProperty(TERMINAL_FONT_FAMILY_CSS_VARIABLE, terminalFontFamilyStack);
    } else {
      rootStyle.removeProperty(TERMINAL_FONT_FAMILY_CSS_VARIABLE);
    }

    return () => {
      for (const cssVariable of TYPOGRAPHY_CSS_VARIABLES) {
        rootStyle.removeProperty(cssVariable);
      }
      rootStyle.removeProperty(TERMINAL_FONT_FAMILY_CSS_VARIABLE);
    };
  }, [
    settings.chatFontSizePx,
    settings.terminalFontSizePx,
    settings.terminalFontFamily,
    pwaZoomScale,
  ]);
}
