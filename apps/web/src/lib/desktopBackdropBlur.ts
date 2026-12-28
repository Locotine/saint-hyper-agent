// FILE: desktopBackdropBlur.ts
// Purpose: Decides whether this window may use CSS `backdrop-filter`.
// Layer: Web desktop-capability helper
// Exports: isBackdropBlurUnsafe

import { isLinuxPlatform } from "./utils";

/**
 * The Linux desktop app runs in WebKitGTK, whose 2.54 compositor can deadlock when an element
 * with a `backdrop-filter` appears while something scrolls: the main thread attaches the new
 * backdrop layer as the scrolling thread flushes the layer tree, each holding the lock the other
 * needs, and the window freezes for good. `data-backdrop-blur="off"` (index.css) drops every
 * blur there and makes the thin fills denser.
 */
export function isBackdropBlurUnsafe(input: { isDesktop: boolean; platform: string }): boolean {
  return input.isDesktop && isLinuxPlatform(input.platform);
}
