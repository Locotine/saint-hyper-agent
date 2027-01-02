import { expect, it, vi } from "vitest";

import { entryScriptOf, watchForNewWebApp } from "./staleClientReload";

function open(served: string | null) {
  const listeners = new Map<string, () => void>();
  const notes = new Map<string, string>();
  const page = { served, hidden: false, busy: false, reload: vi.fn() };
  const watch = () =>
    watchForNewWebApp(() => false, {
      current: () => "/assets/old.js",
      served: async () => page.served,
      hidden: () => page.hidden,
      busy: () => page.busy,
      listen: (event, listener) => {
        listeners.set(event, listener);
        return () => listeners.delete(event);
      },
      storage: {
        getItem: (key) => notes.get(key) ?? null,
        setItem: (key, value) => void notes.set(key, value),
      },
      reload: page.reload,
    });
  const fire = (event: string) => listeners.get(event)?.();
  return { page, watch, fire };
}

it("reads the built entry script of a page", () => {
  const built = '<script type="module" crossorigin src="/assets/index-Ab1.js"></script>';
  expect(entryScriptOf(`<head>${built}</head>`)).toBe("/assets/index-Ab1.js");
  expect(entryScriptOf('<script type="module" src="/src/bootstrap.ts"></script>')).toBeNull();
});

it("reloads an untouched page once for a new web app", async () => {
  const { page, watch } = open("/assets/new.js");
  await watch().check();
  expect(page.reload).toHaveBeenCalledTimes(1);
  // The reload brought the old page again, such as from a cache.
  await watch().check();
  expect(page.reload).toHaveBeenCalledTimes(1);
});

it("waits until a page in use is hidden and has nothing to lose", async () => {
  const { page, watch, fire } = open("/assets/new.js");
  const watching = watch();
  fire("keydown");
  await watching.check();
  page.hidden = true;
  page.busy = true;
  fire("visibilitychange");
  expect(page.reload).not.toHaveBeenCalled();
  page.busy = false;
  fire("visibilitychange");
  expect(page.reload).toHaveBeenCalledTimes(1);
});

it("stays when the server serves the same web app or does not say", async () => {
  for (const served of ["/assets/old.js", null]) {
    const { page, watch } = open(served);
    await watch().check();
    expect(page.reload).not.toHaveBeenCalled();
  }
});
