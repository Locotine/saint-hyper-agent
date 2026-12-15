// FILE: pwaZoom.ts
// Purpose: Termius-style responsive pinch zoom for mobile/PWA shells. Instead of
//          letting the browser bitmap-zoom the viewport (which overflows text on
//          zoom-in and shrinks the app into a floating box on zoom-out), pinch
//          gestures adjust a clamped UI/typography scale factor so all text,
//          controls, and terminals reflow cleanly within 100% of the viewport.
// Layer: Web runtime layout utility

import { useSyncExternalStore } from "react";

export const DEFAULT_PWA_ZOOM_SCALE = 1;
export const MIN_PWA_ZOOM_SCALE = 0.75;
export const MAX_PWA_ZOOM_SCALE = 1.5;
export const PWA_ZOOM_SNAP_DEADZONE = 0.03;
export const PWA_ZOOM_STORAGE_KEY = "saint:pwa-zoom-scale:v1";

let currentPwaZoomScale = DEFAULT_PWA_ZOOM_SCALE;
let initializedFromStorage = false;
const listeners = new Set<() => void>();

export function clampPwaZoomScale(value: number): number {
  if (!Number.isFinite(value) || value <= 0) {
    return DEFAULT_PWA_ZOOM_SCALE;
  }
  const clamped = Math.min(MAX_PWA_ZOOM_SCALE, Math.max(MIN_PWA_ZOOM_SCALE, value));
  return Math.round(clamped * 1000) / 1000;
}

export function snapPwaZoomScale(value: number): number {
  const clamped = clampPwaZoomScale(value);
  if (Math.abs(clamped - DEFAULT_PWA_ZOOM_SCALE) <= PWA_ZOOM_SNAP_DEADZONE) {
    return DEFAULT_PWA_ZOOM_SCALE;
  }
  return clamped;
}

export function computePinchDistance(
  first: { readonly clientX: number; readonly clientY: number },
  second: { readonly clientX: number; readonly clientY: number },
): number {
  return Math.hypot(first.clientX - second.clientX, first.clientY - second.clientY);
}

function applyRootZoomCss(scale: number): void {
  if (typeof document === "undefined") return;
  const rootStyle = document.documentElement.style;
  if (scale === DEFAULT_PWA_ZOOM_SCALE) {
    rootStyle.removeProperty("--pwa-zoom-scale");
  } else {
    rootStyle.setProperty("--pwa-zoom-scale", String(scale));
  }
}

function persistScale(scale: number): void {
  if (typeof window === "undefined") return;
  try {
    if (scale === DEFAULT_PWA_ZOOM_SCALE) {
      window.localStorage.removeItem(PWA_ZOOM_STORAGE_KEY);
    } else {
      window.localStorage.setItem(PWA_ZOOM_STORAGE_KEY, String(scale));
    }
  } catch {
    // Ignore storage quota or private-mode access errors.
  }
}

function emitChange(): void {
  for (const listener of listeners) {
    listener();
  }
}

export function hydratePwaZoomScaleFromStorage(): number {
  if (initializedFromStorage) {
    applyRootZoomCss(currentPwaZoomScale);
    return currentPwaZoomScale;
  }
  initializedFromStorage = true;
  if (typeof window !== "undefined") {
    try {
      const raw = window.localStorage.getItem(PWA_ZOOM_STORAGE_KEY);
      if (raw !== null) {
        const parsed = Number.parseFloat(raw);
        if (Number.isFinite(parsed) && parsed > 0) {
          currentPwaZoomScale = clampPwaZoomScale(parsed);
        }
      }
    } catch {
      // Ignore storage access errors.
    }
  }
  applyRootZoomCss(currentPwaZoomScale);
  emitChange();
  return currentPwaZoomScale;
}

export function readPwaZoomScale(): number {
  return currentPwaZoomScale;
}

export function setPwaZoomScale(
  nextScale: number,
  options?: { readonly persist?: boolean },
): number {
  const clamped = clampPwaZoomScale(nextScale);
  initializedFromStorage = true;
  const changed = clamped !== currentPwaZoomScale;
  currentPwaZoomScale = clamped;
  applyRootZoomCss(clamped);
  if (options?.persist) {
    persistScale(clamped);
  }
  if (changed) {
    emitChange();
  }
  return clamped;
}

export function resetPwaZoomScale(): number {
  initializedFromStorage = true;
  const changed = currentPwaZoomScale !== DEFAULT_PWA_ZOOM_SCALE;
  currentPwaZoomScale = DEFAULT_PWA_ZOOM_SCALE;
  applyRootZoomCss(DEFAULT_PWA_ZOOM_SCALE);
  persistScale(DEFAULT_PWA_ZOOM_SCALE);
  if (changed) {
    emitChange();
  }
  return DEFAULT_PWA_ZOOM_SCALE;
}

export function subscribePwaZoomScale(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function usePwaZoomScale(): number {
  return useSyncExternalStore(
    subscribePwaZoomScale,
    readPwaZoomScale,
    () => DEFAULT_PWA_ZOOM_SCALE,
  );
}
