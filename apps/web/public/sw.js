// Saint PWA Service Worker
// Safe shell caching only: never caches /api/*, /ws, /pair, /attachments/*, or mutations.
const SHELL_CACHE = "saint-shell-v3";
const ASSET_CACHE = "saint-assets-v2";
const PRECACHE_URLS = [
  "/",
  "/manifest.webmanifest",
  "/pwa-192.png",
  "/pwa-512.png",
  "/saint-logo.svg",
];

self.addEventListener("install", (event) => {
  event.waitUntil(
    caches
      .open(SHELL_CACHE)
      .then((cache) =>
        Promise.allSettled(
          PRECACHE_URLS.map((url) =>
            fetch(new Request(url, { cache: "reload" }))
              .then((response) => {
                if (response && response.ok && response.type === "basic") {
                  return cache.put(url, response.clone());
                }
                return undefined;
              })
              .catch(() => undefined),
          ),
        ),
      )
      .then(() => self.skipWaiting()),
  );
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches
      .keys()
      .then((keys) =>
        Promise.all(
          keys
            .filter((key) => key !== SHELL_CACHE && key !== ASSET_CACHE)
            .map((key) => caches.delete(key)),
        ),
      )
      .then(() => self.clients.claim()),
  );
});

function isNetworkOnlyPath(pathname) {
  return (
    pathname === "/ws" ||
    pathname.startsWith("/ws/") ||
    pathname === "/pair" ||
    pathname.startsWith("/pair/") ||
    pathname.startsWith("/api/") ||
    pathname.startsWith("/attachments/")
  );
}

function isImmutableAssetPath(pathname) {
  return (
    pathname.startsWith("/assets/") ||
    pathname.startsWith("/central-icons-fill/") ||
    pathname.startsWith("/central-icons-reversed/")
  );
}

self.addEventListener("fetch", (event) => {
  const request = event.request;
  if (request.method !== "GET") return;

  let url;
  try {
    url = new URL(request.url);
  } catch {
    return;
  }
  if (url.origin !== self.location.origin) return;
  if (isNetworkOnlyPath(url.pathname)) return;

  // Content-hashed build assets: cache-first.
  if (isImmutableAssetPath(url.pathname)) {
    event.respondWith(
      caches.open(ASSET_CACHE).then(async (cache) => {
        const cached = await cache.match(request);
        if (cached) return cached;
        const response = await fetch(request);
        // Older servers answer with the page for a file that an update removed.
        const isPage = response?.headers.get("Content-Type")?.startsWith("text/html");
        if (response && response.ok && response.type === "basic" && !isPage) {
          void cache.put(request, response.clone());
        }
        return response;
      }),
    );
    return;
  }

  // Document navigations: network-first, falling back to cached shell when host is offline
  // so the Multi-Host Connection Hub can load and let the user switch hosts.
  if (request.mode === "navigate") {
    event.respondWith(
      fetch(request)
        .then((response) => {
          if (response && response.ok && response.type === "basic" && !response.redirected) {
            const copy = response.clone();
            void caches.open(SHELL_CACHE).then((cache) => cache.put("/", copy));
          }
          return response;
        })
        .catch(async () => {
          const cache = await caches.open(SHELL_CACHE);
          const cachedShell = await cache.match("/");
          if (cachedShell) return cachedShell;
          return new Response(
            "<!doctype html><html><head><meta charset='utf-8'><meta name='viewport' content='width=device-width,initial-scale=1,viewport-fit=cover'><title>Saint Offline</title></head><body style='margin:0;background:#0b0d12;color:#f3f4f6;font-family:system-ui,sans-serif;display:grid;place-items:center;min-height:100vh;min-height:100dvh;box-sizing:border-box;padding:calc(24px + env(safe-area-inset-top, 0px)) calc(24px + env(safe-area-inset-right, 0px)) calc(24px + env(safe-area-inset-bottom, 0px)) calc(24px + env(safe-area-inset-left, 0px));text-align:center'><div><h1 style='font-size:20px;margin:0 0 8px'>Saint host is unreachable</h1><p style='color:#9ca3af;margin:0 0 16px'>Check that Tailscale and Saint Desktop are running, then reload.</p><button onclick='location.reload()' style='padding:10px 18px;border-radius:8px;border:0;background:#3b82f6;color:#fff;font-size:15px'>Retry</button></div></body></html>",
            { status: 503, headers: { "Content-Type": "text/html; charset=utf-8" } },
          );
        }),
    );
    return;
  }

  // Static public metadata (icons, manifest, favicon): stale-while-revalidate.
  const isStaticPublicAsset =
    url.pathname === "/manifest.webmanifest" ||
    url.pathname === "/saint-logo.svg" ||
    url.pathname.startsWith("/pwa-") ||
    url.pathname.startsWith("/favicon") ||
    url.pathname.startsWith("/apple-touch-icon");
  if (!isStaticPublicAsset) return;

  event.respondWith(
    caches.open(SHELL_CACHE).then(async (cache) => {
      const cached = await cache.match(request);
      const networkPromise = fetch(request)
        .then((response) => {
          if (response && response.ok && response.type === "basic") {
            void cache.put(request, response.clone());
          }
          return response;
        })
        .catch(() => undefined);
      return cached ?? (await networkPromise) ?? Response.error();
    }),
  );
});
