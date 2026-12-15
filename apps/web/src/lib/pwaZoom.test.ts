import { afterEach, describe, expect, it } from "vitest";

import {
  clampPwaZoomScale,
  computePinchDistance,
  DEFAULT_PWA_ZOOM_SCALE,
  MAX_PWA_ZOOM_SCALE,
  MIN_PWA_ZOOM_SCALE,
  readPwaZoomScale,
  resetPwaZoomScale,
  setPwaZoomScale,
  snapPwaZoomScale,
  subscribePwaZoomScale,
} from "./pwaZoom";

afterEach(() => {
  resetPwaZoomScale();
});

describe("pwaZoom", () => {
  it("clamps zoom scale to the responsive Termius-style range and handles invalid values", () => {
    expect(clampPwaZoomScale(0.2)).toBe(MIN_PWA_ZOOM_SCALE);
    expect(clampPwaZoomScale(4.5)).toBe(MAX_PWA_ZOOM_SCALE);
    expect(clampPwaZoomScale(1.25)).toBe(1.25);
    expect(clampPwaZoomScale(Number.NaN)).toBe(DEFAULT_PWA_ZOOM_SCALE);
    expect(clampPwaZoomScale(-2)).toBe(DEFAULT_PWA_ZOOM_SCALE);
  });

  it("snaps near-1.0 scales back to 1.0 within the deadzone", () => {
    expect(snapPwaZoomScale(1.02)).toBe(1);
    expect(snapPwaZoomScale(0.98)).toBe(1);
    expect(snapPwaZoomScale(1.15)).toBe(1.15);
    expect(snapPwaZoomScale(0.8)).toBe(0.8);
  });

  it("computes two-finger Euclidean pinch distance accurately", () => {
    expect(computePinchDistance({ clientX: 0, clientY: 0 }, { clientX: 30, clientY: 40 })).toBe(50);
  });

  it("notifies subscribers when zoom scale changes and resets cleanly", () => {
    const observed: number[] = [];
    const unsubscribe = subscribePwaZoomScale(() => {
      observed.push(readPwaZoomScale());
    });
    try {
      setPwaZoomScale(1.35);
      setPwaZoomScale(0.8);
      resetPwaZoomScale();
      expect(observed).toEqual([1.35, 0.8, 1]);
    } finally {
      unsubscribe();
    }
  });
});
