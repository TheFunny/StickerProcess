// Service Worker for StickerProcess Web / PWA.
// - Cache-first for versioned / heavy engine assets (`ffmpeg-core-st.{js,wasm}`,
//   `ffmpeg.js`, `814.ffmpeg.js`, `webm-muxer.js`, hashed `/assets/*.{js,wasm,css}`).
// - Network-first (with cache fallback) for HTML and unhashed app/glue files so
//   updates land immediately while still working offline.
// Bump CACHE_NAME whenever `scripts/fetch-ffmpeg-core.sh` updates the WASM core tag.
const CACHE_NAME = "stp-v1-st-core-v1";
const SHELL_ASSETS = [
  "./",
  "manifest.webmanifest",
  "favicon.png",
  "ffmpeg.js",
  "814.ffmpeg.js",
  "ffmpeg-engine.js",
  "webcodecs-engine.js",
  "webm-muxer.js",
];

function isCacheFirstPath(pathname) {
  return (
    /ffmpeg-core-st\.(js|wasm)$/.test(pathname) ||
    /(^|\/)(ffmpeg\.js|814\.ffmpeg\.js|webm-muxer\.js)$/.test(pathname) ||
    /\/assets\/.+\.(wasm|js|css)$/.test(pathname)
  );
}

function isCacheableResponse(request, response) {
  if (!response || !response.ok || response.type === "opaque") {
    return false;
  }
  // Cache API rejects 206 Partial Content (and only 200 full responses should be cached).
  if (response.status != null && response.status !== 200) {
    return false;
  }
  const contentType = (response.headers?.get?.("content-type") || "").toLowerCase();
  const isNav = request?.mode === "navigate" || (request?.url || "").endsWith(".html");
  // Pages serves 200 text/html SPA fallback (`404.html`) on missing asset paths — never poison JS/WASM cache.
  if (!isNav && contentType.includes("text/html")) {
    return false;
  }
  return true;
}

async function safeCachePut(cache, request, response) {
  try {
    await cache.put(request, response.clone());
  } catch {
    // QuotaExceededError (mobile/private mode with 29.5MB core) or transient storage error
    // must never fail or discard the live network response.
  }
}

function createFetchHandler({ cachesApi, fetchFn, selfOrigin }) {
  return (event) => {
    const request = event.request;
    if (!request || request.method !== "GET") return;
    const url = new URL(request.url);
    if (url.origin !== selfOrigin) return;

    if (isCacheFirstPath(url.pathname)) {
      event.respondWith(
        (async () => {
          const cache = await cachesApi.open(CACHE_NAME);
          const cached = await cache.match(request);
          if (cached) return cached;
          const response = await fetchFn(request);
          if (isCacheableResponse(request, response)) {
            await safeCachePut(cache, request, response);
          }
          return response;
        })()
      );
      return;
    }

    event.respondWith(
      (async () => {
        const cache = await cachesApi.open(CACHE_NAME);
        try {
          const response = await fetchFn(request);
          if (isCacheableResponse(request, response)) {
            await safeCachePut(cache, request, response);
          }
          return response;
        } catch (err) {
          const cached = await cache.match(request);
          if (cached) return cached;
          if (request.mode === "navigate") {
            const shell = await cache.match("./");
            if (shell) return shell;
          }
          throw err;
        }
      })()
    );
  };
}

if (typeof self !== "undefined" && typeof self.addEventListener === "function") {
  self.addEventListener("install", (event) => {
    event.waitUntil(
      (async () => {
        const cache = await caches.open(CACHE_NAME);
        await Promise.allSettled(
          SHELL_ASSETS.map(async (asset) => {
            const req = new Request(asset);
            const res = await fetch(req);
            if (isCacheableResponse(req, res)) {
              await cache.put(req, res);
            }
          })
        );
        await self.skipWaiting();
      })()
    );
  });

  self.addEventListener("activate", (event) => {
    event.waitUntil(
      (async () => {
        const keys = await caches.keys();
        await Promise.all(
          keys
            .filter((k) => k.startsWith("stp-") && k !== CACHE_NAME)
            .map((k) => caches.delete(k))
        );
        await self.clients.claim();
      })()
    );
  });

  self.addEventListener(
    "fetch",
    createFetchHandler({
      cachesApi: caches,
      fetchFn: (req) => fetch(req),
      selfOrigin: self.location.origin,
    })
  );
}

if (typeof module !== "undefined" && module.exports) {
  module.exports = {
    CACHE_NAME,
    SHELL_ASSETS,
    isCacheFirstPath,
    isCacheableResponse,
    createFetchHandler,
  };
}
