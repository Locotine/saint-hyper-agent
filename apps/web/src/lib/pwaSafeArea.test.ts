import fs from "node:fs";
import path from "node:path";
import { describe, expect, it } from "vitest";

import {
  isAppleTouchDevice,
  resolveStandaloneAppleSafeAreaFallback,
  ZERO_SAFE_AREA_INSETS,
} from "./pwaSafeArea";

const IPHONE_UA =
  "Mozilla/5.0 (iPhone; CPU iPhone OS 18_3 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.3 Mobile/15E148 Safari/604.1";
const IPAD_DESKTOP_UA =
  "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.3 Safari/605.1.15";
const ANDROID_UA =
  "Mozilla/5.0 (Linux; Android 15; Pixel 9 Pro) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/135.0.0.0 Mobile Safari/537.36";

describe("pwaSafeArea", () => {
  it("detects iPhone and iPadOS (including desktop-class MacIntel UA) while excluding macOS and Android", () => {
    expect(
      isAppleTouchDevice({ userAgent: IPHONE_UA, platform: "iPhone", maxTouchPoints: 5 }),
    ).toBe(true);
    expect(
      isAppleTouchDevice({ userAgent: IPAD_DESKTOP_UA, platform: "MacIntel", maxTouchPoints: 5 }),
    ).toBe(true);
    expect(
      isAppleTouchDevice({ userAgent: IPAD_DESKTOP_UA, platform: "MacIntel", maxTouchPoints: 0 }),
    ).toBe(false);
    expect(
      isAppleTouchDevice({ userAgent: ANDROID_UA, platform: "Linux armv8l", maxTouchPoints: 5 }),
    ).toBe(false);
  });

  it.each([
    {
      name: "iPhone 16 Pro Max / 17 Pro Max (portrait)",
      screenWidth: 440,
      screenHeight: 956,
      innerWidth: 440,
      innerHeight: 956,
      expected: { top: 62, right: 0, bottom: 34, left: 0 },
    },
    {
      name: "iPhone 16 Pro / 17 Pro (portrait)",
      screenWidth: 402,
      screenHeight: 874,
      innerWidth: 402,
      innerHeight: 874,
      expected: { top: 62, right: 0, bottom: 34, left: 0 },
    },
    {
      name: "iPhone 14 Pro / 15 / 15 Pro / 16 (portrait)",
      screenWidth: 393,
      screenHeight: 852,
      innerWidth: 393,
      innerHeight: 852,
      expected: { top: 59, right: 0, bottom: 34, left: 0 },
    },
    {
      name: "iPhone 14 Pro Max / 15 Pro Max / 16 Plus (portrait)",
      screenWidth: 430,
      screenHeight: 932,
      innerWidth: 430,
      innerHeight: 932,
      expected: { top: 59, right: 0, bottom: 34, left: 0 },
    },
    {
      name: "iPhone 15 Pro (landscape)",
      screenWidth: 393,
      screenHeight: 852,
      innerWidth: 852,
      innerHeight: 393,
      expected: { top: 0, right: 59, bottom: 21, left: 59 },
    },
    {
      name: "iPhone 12 / 13 / 14 / 16e (portrait)",
      screenWidth: 390,
      screenHeight: 844,
      innerWidth: 390,
      innerHeight: 844,
      expected: { top: 47, right: 0, bottom: 34, left: 0 },
    },
    {
      name: "iPhone 12 Pro Max / 13 Pro Max / 14 Plus (portrait)",
      screenWidth: 428,
      screenHeight: 926,
      innerWidth: 428,
      innerHeight: 926,
      expected: { top: 47, right: 0, bottom: 34, left: 0 },
    },
    {
      name: "iPhone 12/13 mini & X/XS (portrait)",
      screenWidth: 375,
      screenHeight: 812,
      innerWidth: 375,
      innerHeight: 812,
      expected: { top: 50, right: 0, bottom: 34, left: 0 },
    },
    {
      name: "iPhone XR / 11 (portrait)",
      screenWidth: 414,
      screenHeight: 896,
      innerWidth: 414,
      innerHeight: 896,
      expected: { top: 48, right: 0, bottom: 34, left: 0 },
    },
    {
      name: "iPhone SE 2nd/3rd gen (portrait)",
      screenWidth: 375,
      screenHeight: 667,
      innerWidth: 375,
      innerHeight: 667,
      expected: { top: 20, right: 0, bottom: 0, left: 0 },
    },
  ])(
    "returns exact fallback safe-area insets for $name when edge-to-edge standalone reports 0px env()",
    ({ screenWidth, screenHeight, innerWidth, innerHeight, expected }) => {
      expect(
        resolveStandaloneAppleSafeAreaFallback({
          isStandalone: true,
          userAgent: IPHONE_UA,
          platform: "iPhone",
          maxTouchPoints: 5,
          innerWidth,
          innerHeight,
          screenWidth,
          screenHeight,
          envInsets: ZERO_SAFE_AREA_INSETS,
        }),
      ).toEqual(expected);
    },
  );

  it("returns iPad fallback insets for full-screen standalone iPadOS when env() is 0px", () => {
    expect(
      resolveStandaloneAppleSafeAreaFallback({
        isStandalone: true,
        userAgent: IPAD_DESKTOP_UA,
        platform: "MacIntel",
        maxTouchPoints: 5,
        innerWidth: 820,
        innerHeight: 1180,
        screenWidth: 820,
        screenHeight: 1180,
        envInsets: ZERO_SAFE_AREA_INSETS,
      }),
    ).toEqual({ top: 24, right: 0, bottom: 20, left: 0 });
  });

  it("defers to native env(safe-area-inset-*) whenever the OS already provides non-zero insets", () => {
    expect(
      resolveStandaloneAppleSafeAreaFallback({
        isStandalone: true,
        userAgent: IPHONE_UA,
        platform: "iPhone",
        maxTouchPoints: 5,
        innerWidth: 393,
        innerHeight: 852,
        screenWidth: 393,
        screenHeight: 852,
        envInsets: { top: 59, right: 0, bottom: 34, left: 0 },
      }),
    ).toEqual(ZERO_SAFE_AREA_INSETS);
  });

  it("returns zeros when the OS already inset the webview below the status bar, in browser tabs, or on Android/desktop", () => {
    // iOS standalone with non-edge-to-edge status bar (innerHeight < screenHeight)
    expect(
      resolveStandaloneAppleSafeAreaFallback({
        isStandalone: true,
        userAgent: IPHONE_UA,
        platform: "iPhone",
        maxTouchPoints: 5,
        innerWidth: 393,
        innerHeight: 793,
        screenWidth: 393,
        screenHeight: 852,
        envInsets: ZERO_SAFE_AREA_INSETS,
      }),
    ).toEqual(ZERO_SAFE_AREA_INSETS);

    // Normal Safari tab (not standalone)
    expect(
      resolveStandaloneAppleSafeAreaFallback({
        isStandalone: false,
        userAgent: IPHONE_UA,
        platform: "iPhone",
        maxTouchPoints: 5,
        innerWidth: 393,
        innerHeight: 852,
        screenWidth: 393,
        screenHeight: 852,
        envInsets: ZERO_SAFE_AREA_INSETS,
      }),
    ).toEqual(ZERO_SAFE_AREA_INSETS);

    // Android standalone (native env() handles Android 15/16 edge-to-edge; Android <=14 needs 0px)
    expect(
      resolveStandaloneAppleSafeAreaFallback({
        isStandalone: true,
        userAgent: ANDROID_UA,
        platform: "Linux armv8l",
        maxTouchPoints: 5,
        innerWidth: 412,
        innerHeight: 915,
        screenWidth: 412,
        screenHeight: 915,
        envInsets: ZERO_SAFE_AREA_INSETS,
      }),
    ).toEqual(ZERO_SAFE_AREA_INSETS);
  });

  it("preserves top inset while zeroing bottom inset when a virtual keyboard shrinks height after edge-to-edge detection", () => {
    expect(
      resolveStandaloneAppleSafeAreaFallback({
        isStandalone: true,
        userAgent: IPHONE_UA,
        platform: "iPhone",
        maxTouchPoints: 5,
        innerWidth: 393,
        innerHeight: 520,
        screenWidth: 393,
        screenHeight: 852,
        envInsets: ZERO_SAFE_AREA_INSETS,
        preserveEdgeToEdgeWhileKeyboardOpen: true,
      }),
    ).toEqual({ top: 59, right: 0, bottom: 0, left: 0 });
  });

  it("keeps viewport-fit=cover and manifest.webmanifest wired in apps/web/index.html", () => {
    const webRoot = path.resolve(import.meta.dirname, "../..");
    const html = fs.readFileSync(path.join(webRoot, "index.html"), "utf8");
    expect(html).toContain("viewport-fit=cover");
    expect(html).toContain('rel="manifest" href="/manifest.webmanifest"');
    expect(html).toContain('name="apple-mobile-web-app-capable" content="yes"');

    const manifest = JSON.parse(
      fs.readFileSync(path.join(webRoot, "public/manifest.webmanifest"), "utf8"),
    ) as { display?: string; start_url?: string; icons?: Array<{ src: string }> };
    expect(manifest.display).toBe("standalone");
    expect(manifest.start_url).toBe("/");
    expect(manifest.icons?.length).toBeGreaterThanOrEqual(2);
  });
});
