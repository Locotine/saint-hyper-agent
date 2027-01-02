import React from "react";
import ReactDOM from "react-dom/client";
import { RouterProvider } from "@tanstack/react-router";

import "@fontsource-variable/jetbrains-mono";
import "./index.css";

import { appHistory } from "./appNavigation";
import {
  enableArchiveConfirmationOnce,
  preferStableThreadOrderOnce,
  revealHubsRailItemOnce,
  showAllRailUsageAccountsOnce,
} from "./appSettings";
import { getRouter } from "./router";
import { APP_DISPLAY_NAME } from "./branding";
import { isElectron } from "./env";
import { isBackdropBlurUnsafe } from "./lib/desktopBackdropBlur";
import { readDesktopWindowTranslucency } from "./lib/desktopWindowTranslucency";
import { installGlassOverlayCutout } from "./lib/glassOverlayCutout";
import { installLongPressContextMenu } from "./lib/longPressContextMenu";
import { installPwaSafeAreaSync } from "./lib/pwaSafeArea";
import { getNavigatorPlatform } from "./lib/utils";
import { usePwaInstallStore } from "./pwa/pwaInstallStore";

const disposePwaSafeAreaSync = installPwaSafeAreaSync();
if (import.meta.hot) {
  import.meta.hot.dispose(() => {
    disposePwaSafeAreaSync();
  });
}

if (usePwaInstallStore.getState().isIos) {
  const disposeLongPress = installLongPressContextMenu();
  if (import.meta.hot) import.meta.hot.dispose(disposeLongPress);
}

// Before the first render: settings hooks read the stored rail on mount.
revealHubsRailItemOnce();
enableArchiveConfirmationOnce();
showAllRailUsageAccountsOnce();
preferStableThreadOrderOnce();

const router = getRouter(appHistory);
const rootElement = document.getElementById("root") as HTMLElement;

document.title = APP_DISPLAY_NAME;

// A file dropped where no drop zone takes it would make the webview navigate to that file and
// replace the whole app (WebKitGTK shows a blank window). Bubble phase, so real drop zones run first.
const blockStrayFileDrop = (event: DragEvent) => {
  if (event.dataTransfer?.types.includes("Files")) event.preventDefault();
};
window.addEventListener("dragover", blockStrayFileDrop);
window.addEventListener("drop", blockStrayFileDrop);

if (isElectron) {
  document.documentElement.dataset.runtime = "electron";
  if (isBackdropBlurUnsafe({ isDesktop: isElectron, platform: getNavigatorPlatform() })) {
    document.documentElement.dataset.backdropBlur = "off";
  }
  // Desktop windows backed by macOS vibrancy or the Hyprland compositor blur are transparent
  // (see the desktop shell window setup). A `backdrop-filter` cannot hide page
  // content over a see-through region there, so floating overlays get the page cut out from
  // under them instead.
  if (readDesktopWindowTranslucency() !== null) {
    document.documentElement.dataset.windowTransparent = "true";
    const disposeGlassOverlayCutout = installGlassOverlayCutout(rootElement);
    if (import.meta.hot) import.meta.hot.dispose(disposeGlassOverlayCutout);
  }
}

ReactDOM.createRoot(rootElement).render(
  <React.StrictMode>
    <RouterProvider router={router} />
  </React.StrictMode>,
);
