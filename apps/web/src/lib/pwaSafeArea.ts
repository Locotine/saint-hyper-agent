// FILE: pwaSafeArea.ts
// Purpose: Ensures installed mobile PWAs never clip under iOS/iPadOS status bars, notches,
//          Dynamic Islands, or home indicators even if an installed WebClip reports
//          env(safe-area-inset-*) as 0px while rendering edge-to-edge.
// Layer: Web runtime layout utility
// Exports: resolveStandaloneAppleSafeAreaFallback, installPwaSafeAreaSync

import {
  computePinchDistance,
  hydratePwaZoomScaleFromStorage,
  readPwaZoomScale,
  setPwaZoomScale,
  snapPwaZoomScale,
} from "./pwaZoom";

export interface SafeAreaInsets {
  readonly top: number;
  readonly right: number;
  readonly bottom: number;
  readonly left: number;
}

export const ZERO_SAFE_AREA_INSETS: SafeAreaInsets = {
  top: 0,
  right: 0,
  bottom: 0,
  left: 0,
};

export interface StandaloneSafeAreaProbeInput {
  readonly isStandalone: boolean;
  readonly userAgent: string;
  readonly platform: string;
  readonly maxTouchPoints: number;
  readonly innerWidth: number;
  readonly innerHeight: number;
  readonly screenWidth: number;
  readonly screenHeight: number;
  readonly envInsets: SafeAreaInsets;
  /** True when the current orientation was previously observed rendering edge-to-edge
   *  (`innerHeight ≈ screenHeight`) and only height subsequently shrank (e.g. virtual keyboard). */
  readonly preserveEdgeToEdgeWhileKeyboardOpen?: boolean;
}

const EDGE_TO_EDGE_TOLERANCE_PX = 2;

export function isAppleTouchDevice(input: {
  readonly userAgent: string;
  readonly platform: string;
  readonly maxTouchPoints: number;
}): boolean {
  if (/iPhone|iPad|iPod/i.test(input.userAgent)) return true;
  // iPadOS 13+ reports Macintosh in UA and MacIntel in platform while exposing touch points.
  return input.platform === "MacIntel" && input.maxTouchPoints > 1;
}

/**
 * Computes conservative fallback safe-area insets ONLY when an installed iOS/iPadOS standalone
 * PWA is demonstrably rendered edge-to-edge under system chrome (`innerHeight ≈ logicalScreenHeight`)
 * yet CSS `env(safe-area-inset-*)` reported all zeros (for example on stale iOS Home Screen
 * WebClips or cold-start WebKit quirks). Whenever native `env(safe-area-inset-*)` is non-zero,
 * or the OS already reserves status-bar space outside the webview (`innerHeight < screenHeight`),
 * this returns zeros so the OS metrics stay authoritative.
 */
export function resolveStandaloneAppleSafeAreaFallback(
  input: StandaloneSafeAreaProbeInput,
): SafeAreaInsets {
  if (!input.isStandalone || !isAppleTouchDevice(input)) {
    return ZERO_SAFE_AREA_INSETS;
  }

  // Native env() insets already populated — trust the OS/browser directly.
  if (
    input.envInsets.top > 0 ||
    input.envInsets.right > 0 ||
    input.envInsets.bottom > 0 ||
    input.envInsets.left > 0
  ) {
    return ZERO_SAFE_AREA_INSETS;
  }

  const shortSide = Math.round(Math.min(input.screenWidth, input.screenHeight));
  const longSide = Math.round(Math.max(input.screenWidth, input.screenHeight));
  if (shortSide <= 0 || longSide <= 0) {
    return ZERO_SAFE_AREA_INSETS;
  }

  const isLandscape = input.innerWidth > input.innerHeight;
  const expectedViewportHeight = isLandscape ? shortSide : longSide;
  const expectedViewportWidth = isLandscape ? longSide : shortSide;
  const spansFullWidth = input.innerWidth >= expectedViewportWidth - EDGE_TO_EDGE_TOLERANCE_PX;
  const spansFullScreen =
    spansFullWidth && input.innerHeight >= expectedViewportHeight - EDGE_TO_EDGE_TOLERANCE_PX;
  const keyboardShrankHeight =
    !spansFullScreen &&
    spansFullWidth &&
    input.preserveEdgeToEdgeWhileKeyboardOpen === true &&
    input.innerHeight < expectedViewportHeight - 80;

  // If the OS already inset the webview below the status bar (innerHeight < screenHeight),
  // adding fallback padding would create a duplicate blank band.
  if (!spansFullScreen && !keyboardShrankHeight) {
    return ZERO_SAFE_AREA_INSETS;
  }

  const isIpad = /iPad/i.test(input.userAgent) || shortSide >= 700;
  if (isIpad) {
    // Modern iPads: 24px status bar top, 20px home-indicator bottom across orientations.
    return { top: 24, right: 0, bottom: keyboardShrankHeight ? 0 : 20, left: 0 };
  }

  // iPhone screen catalog (logical CSS px):
  // - 402×874 / 440×956: iPhone 16 Pro / 16 Pro Max / 17 / 17 Pro / 17 Pro Max (Dynamic Island, 62px)
  // - 393×852 / 430×932 / 420×912: iPhone 14 Pro / 15 / 15 Pro / 16 / 16 Plus / 17 Air (Dynamic Island, 59px)
  // - 360×780 / 375×812: iPhone 12/13 mini (50px) & X/XS/11 Pro (44px) -> 50px clears both safely
  // - 414×896: iPhone XR / 11 / XS Max / 11 Pro Max (48px)
  // - 390×844 / 428×926: iPhone 12 / 13 / 14 / 14 Plus / 16e (47px)
  // - 320×568 / 375×667 / 414×736: iPhone SE / 8 / 8 Plus (20px, no home indicator)
  let cutoutInset: number;
  let hasHomeIndicator = true;

  if (
    (shortSide === 402 && longSide === 874) ||
    (shortSide === 440 && longSide === 956) ||
    longSide >= 940
  ) {
    cutoutInset = 62;
  } else if (
    (shortSide === 393 && longSide === 852) ||
    (shortSide === 430 && longSide === 932) ||
    (shortSide === 420 && longSide === 912) ||
    (shortSide >= 393 &&
      longSide >= 850 &&
      !(shortSide === 414 && longSide === 896) &&
      !(shortSide === 428 && longSide === 926))
  ) {
    cutoutInset = 59;
  } else if ((shortSide === 360 && longSide === 780) || (shortSide === 375 && longSide === 812)) {
    cutoutInset = 50;
  } else if (shortSide === 414 && longSide === 896) {
    cutoutInset = 48;
  } else if ((shortSide === 390 && longSide === 844) || (shortSide === 428 && longSide === 926)) {
    cutoutInset = 47;
  } else if (longSide >= 780) {
    cutoutInset = 50;
  } else {
    cutoutInset = 20;
    hasHomeIndicator = false;
  }

  if (isLandscape) {
    return {
      top: 0,
      right: hasHomeIndicator ? cutoutInset : 0,
      bottom: hasHomeIndicator && !keyboardShrankHeight ? 21 : 0,
      left: hasHomeIndicator ? cutoutInset : 0,
    };
  }

  return {
    top: cutoutInset,
    right: 0,
    bottom: hasHomeIndicator && !keyboardShrankHeight ? 34 : 0,
    left: 0,
  };
}

function measureNativeEnvSafeAreaInsets(): SafeAreaInsets {
  if (typeof document === "undefined" || !document.body) {
    return ZERO_SAFE_AREA_INSETS;
  }
  const probe = document.createElement("div");
  probe.style.cssText =
    "position:fixed;inset:0;visibility:hidden;pointer-events:none;z-index:-1;" +
    "padding-top:env(safe-area-inset-top,0px);" +
    "padding-right:env(safe-area-inset-right,0px);" +
    "padding-bottom:env(safe-area-inset-bottom,0px);" +
    "padding-left:env(safe-area-inset-left,0px);";
  document.body.appendChild(probe);
  const style = window.getComputedStyle(probe);
  const insets: SafeAreaInsets = {
    top: Number.parseFloat(style.paddingTop) || 0,
    right: Number.parseFloat(style.paddingRight) || 0,
    bottom: Number.parseFloat(style.paddingBottom) || 0,
    left: Number.parseFloat(style.paddingLeft) || 0,
  };
  probe.remove();
  return insets;
}

function isRunningStandalonePwa(): boolean {
  if (typeof window === "undefined") return false;
  const nav = navigator as Navigator & { standalone?: boolean };
  if (nav.standalone === true) return true;
  if (typeof window.matchMedia !== "function") return false;
  return (
    window.matchMedia("(display-mode: standalone)").matches ||
    window.matchMedia("(display-mode: fullscreen)").matches
  );
}

function applyFallbackCssVars(insets: SafeAreaInsets): void {
  const root = document.documentElement;
  root.style.setProperty("--app-safe-area-top-fallback", `${insets.top}px`);
  root.style.setProperty("--app-safe-area-right-fallback", `${insets.right}px`);
  root.style.setProperty("--app-safe-area-bottom-fallback", `${insets.bottom}px`);
  root.style.setProperty("--app-safe-area-left-fallback", `${insets.left}px`);
}

function shouldPreventViewportPinchZoom(target: EventTarget | null): boolean {
  if (target instanceof Element && target.closest('[data-allow-pinch-zoom="true"]')) {
    return false;
  }
  return true;
}

/** A pinch with a finger on an image or diagram that zooms itself is never the app's. */
function shouldPreventViewportPinch(event: TouchEvent): boolean {
  return (
    shouldPreventViewportPinchZoom(event.target) &&
    [...event.touches].every((touch) => shouldPreventViewportPinchZoom(touch.target))
  );
}

function isTouchViewportContext(): boolean {
  if (typeof window === "undefined") return false;
  if (isRunningStandalonePwa()) return true;
  if (
    isAppleTouchDevice({
      userAgent: navigator.userAgent,
      platform: navigator.platform ?? "",
      maxTouchPoints: navigator.maxTouchPoints ?? 0,
    })
  ) {
    return true;
  }
  return typeof window.matchMedia === "function" && window.matchMedia("(pointer: coarse)").matches;
}

/**
 * Installs a lightweight listener that evaluates the Apple standalone safe-area fallback
 * on startup and viewport/orientation changes, and locks native-app viewport zoom on touch/PWA
 * devices so iOS Safari cannot pinch-zoom or double-tap-zoom the app shell.
 */
export function installPwaSafeAreaSync(): () => void {
  if (typeof window === "undefined" || typeof document === "undefined") {
    return () => {};
  }

  const detectedEdgeToEdgeByOrientation = new Map<"portrait" | "landscape", boolean>();

  const sync = () => {
    const innerWidth = window.innerWidth;
    const innerHeight = window.innerHeight;
    const orientation: "portrait" | "landscape" =
      innerWidth > innerHeight ? "landscape" : "portrait";
    const insets = resolveStandaloneAppleSafeAreaFallback({
      isStandalone: isRunningStandalonePwa(),
      userAgent: navigator.userAgent,
      platform: navigator.platform ?? "",
      maxTouchPoints: navigator.maxTouchPoints ?? 0,
      innerWidth,
      innerHeight,
      screenWidth: window.screen?.width ?? 0,
      screenHeight: window.screen?.height ?? 0,
      envInsets: measureNativeEnvSafeAreaInsets(),
      preserveEdgeToEdgeWhileKeyboardOpen:
        detectedEdgeToEdgeByOrientation.get(orientation) === true,
    });
    if (insets.top > 0 || insets.left > 0 || insets.right > 0) {
      detectedEdgeToEdgeByOrientation.set(orientation, true);
    }
    applyFallbackCssVars(insets);
  };

  // Intercept native browser pinch-zoom on touch/PWA shells so the viewport never
  // bitmap-zooms (overflowing text or shrinking into a floating box), and translate
  // pinch gestures into responsive UI/typography scaling (Termius-style reflow).
  hydratePwaZoomScaleFromStorage();

  let gestureActive = false;
  let gestureStartScale = readPwaZoomScale();
  let pinchStartDistance = 0;
  let pinchStartScale = readPwaZoomScale();
  let pendingZoomScale: number | null = null;
  let zoomRafId: number | null = null;

  const scheduleZoomApply = (nextScale: number) => {
    pendingZoomScale = nextScale;
    if (zoomRafId !== null) return;
    zoomRafId = window.requestAnimationFrame(() => {
      zoomRafId = null;
      if (pendingZoomScale !== null) {
        const scaleToApply = pendingZoomScale;
        pendingZoomScale = null;
        setPwaZoomScale(scaleToApply, { persist: false });
      }
    });
  };

  const commitZoomScale = () => {
    if (zoomRafId !== null) {
      window.cancelAnimationFrame(zoomRafId);
      zoomRafId = null;
    }
    const base = pendingZoomScale ?? readPwaZoomScale();
    pendingZoomScale = null;
    setPwaZoomScale(snapPwaZoomScale(base), { persist: true });
  };

  const handleGestureStart = (event: Event) => {
    if (!shouldPreventViewportPinchZoom(event.target)) return;
    if (event.cancelable) event.preventDefault();
    gestureActive = true;
    pinchStartDistance = 0;
    gestureStartScale = readPwaZoomScale();
  };

  const handleGestureChange = (event: Event) => {
    if (!shouldPreventViewportPinchZoom(event.target)) return;
    if (event.cancelable) event.preventDefault();
    const rawScale = (event as Event & { scale?: number }).scale;
    if (typeof rawScale === "number" && Number.isFinite(rawScale) && rawScale > 0) {
      if (!gestureActive) {
        gestureActive = true;
        gestureStartScale = readPwaZoomScale();
      }
      scheduleZoomApply(gestureStartScale * rawScale);
    }
  };

  const handleGestureEnd = (event: Event) => {
    if (!shouldPreventViewportPinchZoom(event.target)) return;
    if (event.cancelable) event.preventDefault();
    gestureActive = false;
    commitZoomScale();
  };

  const handleTouchStart = (event: TouchEvent) => {
    if (event.touches.length !== 2) return;
    if (!shouldPreventViewportPinch(event)) return;
    if (event.cancelable) event.preventDefault();
    if (gestureActive) return;
    const first = event.touches[0];
    const second = event.touches[1];
    if (!first || !second) return;
    const distance = computePinchDistance(first, second);
    if (distance > 0) {
      pinchStartDistance = distance;
      pinchStartScale = readPwaZoomScale();
    }
  };

  const handleTouchMove = (event: TouchEvent) => {
    if (event.touches.length <= 1) return;
    if (!shouldPreventViewportPinch(event)) return;
    if (event.cancelable) event.preventDefault();
    if (gestureActive || event.touches.length !== 2) return;
    const first = event.touches[0];
    const second = event.touches[1];
    if (!first || !second) return;
    const currentDistance = computePinchDistance(first, second);
    if (currentDistance <= 0) return;
    if (pinchStartDistance <= 0) {
      pinchStartDistance = currentDistance;
      pinchStartScale = readPwaZoomScale();
      return;
    }
    scheduleZoomApply(pinchStartScale * (currentDistance / pinchStartDistance));
  };

  const handleTouchEnd = (event: TouchEvent) => {
    if (event.touches.length >= 2) return;
    if (pinchStartDistance > 0) {
      pinchStartDistance = 0;
      commitZoomScale();
    }
  };

  const handleWheelPinch = (event: WheelEvent) => {
    if (!event.ctrlKey) return;
    if (!isTouchViewportContext()) return;
    if (!shouldPreventViewportPinchZoom(event.target)) return;
    if (event.cancelable) event.preventDefault();
    const factor = Math.exp(-event.deltaY * 0.004);
    if (!Number.isFinite(factor) || factor <= 0) return;
    setPwaZoomScale(snapPwaZoomScale(readPwaZoomScale() * factor), { persist: true });
  };

  sync();
  const rafId = window.requestAnimationFrame(sync);
  window.addEventListener("resize", sync);
  window.addEventListener("orientationchange", sync);
  window.addEventListener("gesturestart", handleGestureStart, { passive: false, capture: true });
  window.addEventListener("gesturechange", handleGestureChange, { passive: false, capture: true });
  window.addEventListener("gestureend", handleGestureEnd, { passive: false, capture: true });
  window.addEventListener("touchstart", handleTouchStart, { passive: false, capture: true });
  window.addEventListener("touchmove", handleTouchMove, { passive: false, capture: true });
  window.addEventListener("touchend", handleTouchEnd, { passive: true, capture: true });
  window.addEventListener("touchcancel", handleTouchEnd, { passive: true, capture: true });
  window.addEventListener("wheel", handleWheelPinch, { passive: false, capture: true });
  const standaloneMql =
    typeof window.matchMedia === "function"
      ? window.matchMedia("(display-mode: standalone)")
      : null;
  standaloneMql?.addEventListener?.("change", sync);

  return () => {
    window.cancelAnimationFrame(rafId);
    if (zoomRafId !== null) {
      window.cancelAnimationFrame(zoomRafId);
    }
    window.removeEventListener("resize", sync);
    window.removeEventListener("orientationchange", sync);
    window.removeEventListener("gesturestart", handleGestureStart, true);
    window.removeEventListener("gesturechange", handleGestureChange, true);
    window.removeEventListener("gestureend", handleGestureEnd, true);
    window.removeEventListener("touchstart", handleTouchStart, true);
    window.removeEventListener("touchmove", handleTouchMove, true);
    window.removeEventListener("touchend", handleTouchEnd, true);
    window.removeEventListener("touchcancel", handleTouchEnd, true);
    window.removeEventListener("wheel", handleWheelPinch, true);
    standaloneMql?.removeEventListener?.("change", sync);
  };
}
