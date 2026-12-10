// FILE: pwaInstallStore.ts
// Purpose: Manages PWA Service Worker registration (secure web contexts only, never desktop)
//          and native beforeinstallprompt / iOS Add-to-Home-Screen install UX state.
// Layer: Web PWA infrastructure

import { create } from "zustand";
import { isElectron } from "~/env";

interface BeforeInstallPromptEvent extends Event {
  readonly platforms: readonly string[];
  readonly userChoice: Promise<{ readonly outcome: "accepted" | "dismissed" }>;
  prompt(): Promise<void>;
}

function detectStandalone(): boolean {
  if (typeof window === "undefined") return false;
  return (
    (typeof window.matchMedia === "function" &&
      window.matchMedia("(display-mode: standalone)").matches) ||
    (navigator as Navigator & { standalone?: boolean }).standalone === true
  );
}

function detectIos(): boolean {
  if (typeof navigator === "undefined") return false;
  const ua = navigator.userAgent || "";
  return (
    /iPhone|iPad|iPod/i.test(ua) ||
    (navigator.platform === "MacIntel" && navigator.maxTouchPoints > 1)
  );
}

interface PwaInstallState {
  readonly isStandalone: boolean;
  readonly isIos: boolean;
  readonly isSecureContext: boolean;
  readonly canPromptInstall: boolean;
  readonly promptInstall: () => Promise<"accepted" | "dismissed" | "unavailable">;
}

let deferredPromptEvent: BeforeInstallPromptEvent | null = null;
let initialized = false;

export const usePwaInstallStore = create<PwaInstallState>((set) => ({
  isStandalone: detectStandalone(),
  isIos: detectIos(),
  isSecureContext: typeof window !== "undefined" ? window.isSecureContext : false,
  canPromptInstall: false,
  promptInstall: async () => {
    const promptEvent = deferredPromptEvent;
    if (!promptEvent) return "unavailable";
    try {
      await promptEvent.prompt();
      const choice = await promptEvent.userChoice;
      if (choice.outcome === "accepted") {
        deferredPromptEvent = null;
        set({ canPromptInstall: false, isStandalone: true });
      }
      return choice.outcome;
    } catch {
      return "unavailable";
    }
  },
}));

export function initPwaSupport(): void {
  if (initialized || isElectron || typeof window === "undefined") return;
  initialized = true;

  const updateStandalone = () => {
    usePwaInstallStore.setState({
      isStandalone: detectStandalone(),
      isSecureContext: window.isSecureContext,
    });
  };
  updateStandalone();

  window.addEventListener("beforeinstallprompt", (event) => {
    event.preventDefault();
    deferredPromptEvent = event as BeforeInstallPromptEvent;
    usePwaInstallStore.setState({ canPromptInstall: true });
  });

  window.addEventListener("appinstalled", () => {
    deferredPromptEvent = null;
    usePwaInstallStore.setState({ canPromptInstall: false, isStandalone: true });
  });

  if (typeof window.matchMedia === "function") {
    const media = window.matchMedia("(display-mode: standalone)");
    media.addEventListener?.("change", updateStandalone);
  }

  // Register Service Worker only in production web/PWA builds on secure origins
  // (never in Vite dev or automated browser tests where MSW owns the root scope).
  if (
    import.meta.env.PROD &&
    import.meta.env.MODE !== "test" &&
    !navigator.webdriver &&
    window.isSecureContext &&
    "serviceWorker" in navigator
  ) {
    window.addEventListener(
      "load",
      () => {
        void navigator.serviceWorker.register("/sw.js", { scope: "/" }).catch(() => undefined);
      },
      { once: true },
    );
    if (document.readyState === "complete") {
      void navigator.serviceWorker.register("/sw.js", { scope: "/" }).catch(() => undefined);
    }
  }
}
