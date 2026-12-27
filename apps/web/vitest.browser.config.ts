import { fileURLToPath } from "node:url";
import { playwright } from "@vitest/browser-playwright";
import { defineConfig, mergeConfig } from "vitest/config";

import { resolvePlaywrightChromiumLaunchOptions } from "./playwrightChromiumLaunchOptions";
import viteConfig from "./vite.config";

const srcPath = fileURLToPath(new URL("./src", import.meta.url));

function resolvePlaywrightProvider() {
  const launchOptions = resolvePlaywrightChromiumLaunchOptions();
  // Without this, a computer with animations turned off fails every test about motion.
  const contextOptions = { reducedMotion: "no-preference" } as const;
  return playwright(launchOptions ? { launchOptions, contextOptions } : { contextOptions });
}

export default mergeConfig(
  viteConfig,
  defineConfig({
    ...(process.env.VITEST_BROWSER_CACHE_DIR
      ? { cacheDir: process.env.VITEST_BROWSER_CACHE_DIR }
      : {}),
    // Prebundle direct hook dependencies so restored caches cannot reload tests mid-run.
    optimizeDeps: {
      include: [
        "react-dom/client",
        "zustand/vanilla/shallow",
        "@lexical/react/useLexicalEditable",
        // Loaded by the Office viewers and their workers once a document is open.
        "@betteroffice/docx/editor",
        "@betteroffice/docx/layout",
        "@betteroffice/docx/layout/render",
        "@betteroffice/docx/yrs",
        "@betteroffice/fonts",
        "@betteroffice/pptx",
        "@betteroffice/xlsx",
        "@betteroffice/xlsx/headless",
        "jszip",
        "saxes",
      ],
    },
    resolve: {
      alias: {
        "~": srcPath,
      },
    },
    test: {
      include: [
        "src/components/**/*.browser.tsx",
        "src/hooks/**/*.browser.ts",
        "src/hooks/**/*.browser.tsx",
        "src/lib/**/*.browser.ts",
        "src/lib/**/*.browser.tsx",
      ],
      // Browser component tests share page-level mock infrastructure; run files serially
      // so one spec cannot steal another spec's WebSocket/native-API events.
      fileParallelism: false,
      maxWorkers: 1,
      // `[geometry:linux]` specs pin Linux font metrics (they fail by tens of pixels on
      // Windows/macOS), so only Linux runs them here. The geometry config overrides this.
      ...(process.platform === "linux" ? {} : { testNamePattern: /^(?!.*\[geometry:linux\])/ }),
      browser: {
        enabled: true,
        provider: resolvePlaywrightProvider(),
        instances: [{ browser: "chromium" }],
        headless: true,
        // Vitest 4.1.12 / Playwright 1.65 scale the default 414px test frame down in
        // headless mode, so clicks near its right edge miss their target. A desktop-sized
        // frame avoids the scaling; specs that need a narrow layout set page.viewport().
        viewport: { width: 1280, height: 900 },
        api: {
          // Vitest's default 63315 falls inside common Windows/Hyper-V
          // excluded-port ranges. Keep the local browser harness on IPv4 and
          // allow CI or developers to override the fallback port.
          host: process.env.VITEST_BROWSER_API_HOST ?? "127.0.0.1",
          port: Number(process.env.VITEST_BROWSER_API_PORT ?? 51_100),
        },
      },
      // The full desktop route graph can take more than 30 seconds to compile
      // on a cold Windows cache before an individual browser test can proceed.
      testTimeout: 90_000,
      hookTimeout: 90_000,
    },
  }),
);
