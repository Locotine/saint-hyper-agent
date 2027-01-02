// FILE: staleClientReload.ts
// Purpose: Brings an open browser tab or installed PWA to the web app its server now serves. An
//          updated server would otherwise go on with the old JavaScript until someone reloads.
// Layer: Web PWA runtime
// Exports: entryScriptOf, watchForNewWebApp

import { isElectron } from "../env";

const RELOADED_FOR_KEY = "saint:reloaded-for-web-app";

/** The path of the built entry script in a page. The dev server has none. */
export function entryScriptOf(html: string): string | null {
  return /<script[^>]+src="[^"]*?(\/assets\/[^"]+\.js)"/.exec(html)?.[1] ?? null;
}

interface Page {
  /** The entry script this page runs. */
  readonly current: () => string | null;
  /** The entry script the server serves now; null when that is unknown. */
  readonly served: () => Promise<string | null>;
  readonly hidden: () => boolean;
  /** Text in a dialog or an unsaved file, which a reload would lose. Drafts are kept. */
  readonly busy: () => boolean;
  readonly listen: (event: string, listener: () => void) => () => void;
  readonly storage: Pick<Storage, "getItem" | "setItem">;
  readonly reload: () => void;
}

function hasTextInDialog(): boolean {
  const fields = document.querySelectorAll<HTMLInputElement | HTMLTextAreaElement>(
    '[role="dialog"] :is(input, textarea), [role="alertdialog"] :is(input, textarea)',
  );
  return [...fields].some(
    (field) => field.type !== "checkbox" && field.type !== "radio" && field.value.trim() !== "",
  );
}

function browserPage(busy: () => boolean): Page {
  return {
    current: () => entryScriptOf(document.head.innerHTML + document.body.innerHTML),
    served: async () => {
      const response = await fetch("/", { cache: "no-store" });
      return response.ok && !response.redirected ? entryScriptOf(await response.text()) : null;
    },
    hidden: () => document.visibilityState === "hidden",
    busy: () => hasTextInDialog() || busy(),
    listen: (event, listener) => {
      document.addEventListener(event, listener, true);
      return () => document.removeEventListener(event, listener, true);
    },
    storage: window.sessionStorage,
    reload: () => window.location.reload(),
  };
}

/**
 * Reloads once per new web app, only while nobody is using the page: it is hidden, or was just
 * opened or brought back and not touched yet. `check` is for every new connection to the server.
 */
export function watchForNewWebApp(
  busy: () => boolean,
  page: Page | null = isElectron ? null : browserPage(busy),
): { readonly check: () => Promise<void>; readonly stop: () => void } {
  const current = page?.current() ?? null;
  if (!page || !current) return { check: async () => undefined, stop: () => undefined };

  let waiting: string | null = null;
  let touched = false;
  const reloadIfUnused = () => {
    if (!waiting || (touched && !page.hidden()) || page.busy()) return;
    try {
      if (page.storage.getItem(RELOADED_FOR_KEY) === waiting) return;
      page.storage.setItem(RELOADED_FOR_KEY, waiting);
    } catch {
      // Without a note of it the page could reload forever.
      return;
    }
    page.reload();
  };
  const touch = () => {
    touched = true;
  };
  const stops = [
    page.listen("pointerdown", touch),
    page.listen("keydown", touch),
    page.listen("visibilitychange", () => {
      if (!page.hidden()) touched = false;
      reloadIfUnused();
    }),
  ];
  return {
    check: async () => {
      const served = await page.served().catch(() => null);
      waiting = served && served !== current ? served : null;
      reloadIfUnused();
    },
    stop: () => stops.forEach((stop) => stop()),
  };
}
