import { describe, expect, it } from "vitest";
import { isBackdropBlurUnsafe } from "./desktopBackdropBlur";

describe("isBackdropBlurUnsafe", () => {
  it.each([
    { isDesktop: true, platform: "Linux x86_64", unsafe: true },
    { isDesktop: true, platform: "Linux aarch64", unsafe: true },
    { isDesktop: true, platform: "MacIntel", unsafe: false },
    { isDesktop: true, platform: "Win32", unsafe: false },
    { isDesktop: false, platform: "Linux x86_64", unsafe: false },
  ])("is $unsafe for $platform (desktop: $isDesktop)", ({ unsafe, ...input }) => {
    expect(isBackdropBlurUnsafe(input)).toBe(unsafe);
  });
});
