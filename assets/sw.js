// Service Worker for StickerProcess Web / PWA.
// - Cache-first ONLY for versioned/immutable assets (`ffmpeg-core-st.{js,wasm}` tied to
//   CACHE_NAME, and content-hashed `/assets/*.{js,wasm,css}` built by dx).
// - Network-first (with cache fallback) for HTML and all unhashed scripts/wrappers
//   (`ffmpeg.js`, `814.ffmpeg.js`, `webm-muxer.js`, `ffmpeg-engine.js`, `webcodecs-engine.js`)
//   so updates take effect immediately while remaining available offline.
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
    /\/assets\/.+\.(wasm|js|css)$/.test(pathname)
  );
}

// Match dx content-hashed assets like `/StickerProcess/assets/StickerProcess-dxh123abc.wasm`
// so caching a new hash prunes superseded builds instead of growing the cache indefinitely.
const HASHED_ASSET_RE = /^(.*\/assets\/.+?)-[a-z0-9_]{6,}\.(wasm|js|css)$/i;

async function pruneSupersededAssets(cache, currentUrl) {
  if (typeof cache?.keys !== "function" || typeof cache?.delete !== "function") {
    return;
  }
  let currentPath;
  try {
    currentPath = new URL(currentUrl).pathname;
  } catch {
    return;
  }
  const match = HASHED_ASSET_RE.exec(currentPath);
  if (!match) return;
  const [, prefix, ext] = match;
  const keys = await cache.keys();
  await Promise.all(
    keys
      .filter((req) => {
        try {
          const p = new URL(req.url).pathname;
          if (p === currentPath) return false;
          const m = HASHED_ASSET_RE.exec(p);
          return m && m[1] === prefix && m[2].toLowerCase() === ext.toLowerCase();
        } catch {
          return false;
        }
      })
      .map((req) => cache.delete(req))
  );
}

// Extract same-origin hashed `/assets/*.{js,wasm,css}` URLs referenced by an HTML shell so
// `install` can precache the new HTML together with its matching bundles atomically.
function extractReferencedAssets(html, baseUrl) {
  const found = new Set();
  const re = /(?:src|href)=["']([^"']*\/assets\/[^"']+\.(?:js|wasm|css))["']/gi;
  let m;
  while ((m = re.exec(html)) !== null) {
    try {
      found.add(new URL(m[1], baseUrl).href);
    } catch {
      // ignore malformed URL
    }
  }
  return Array.from(found);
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
            await pruneSupersededAssets(cache, request.url).catch(() => {});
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
        // Cache non-HTML shell assets first, then fetch "./" together with its referenced
        // hashed bundles so we never overwrite cached HTML with uncached v2 bundle pointers.
        await Promise.allSettled(
          SHELL_ASSETS.filter((asset) => asset !== "./").map(async (asset) => {
            const req = new Request(asset);
            const res = await fetch(req);
            if (isCacheableResponse(req, res)) {
              await safeCachePut(cache, req, res);
            }
          })
        );
        try {
          const shellReq = new Request("./");
          const shellRes = await fetch(shellReq);
          if (isCacheableResponse(shellReq, shellRes)) {
            const html = await shellRes.clone().text();
            const refs = extractReferencedAssets(html, self.location.href);
            const bundleResults = await Promise.all(
              refs.map(async (href) => {
                const req = new Request(href);
                const res = await fetch(req);
                if (!isCacheableResponse(req, res)) return false;
                await safeCachePut(cache, req, res);
                await pruneSupersededAssets(cache, href).catch(() => {});
                return true;
              })
            );
            if (bundleResults.every(Boolean)) {
              await safeCachePut(cache, shellReq, shellRes);
            }
          }
        } catch {
          // Offline or transient error during install: preserve existing cached shell.
        }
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
    pruneSupersededAssets,
    extractReferencedAssets,
    createFetchHandler,
  };
}
