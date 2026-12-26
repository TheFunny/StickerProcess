const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");

const {
  CACHE_NAME,
  SHELL_ASSETS,
  isCacheFirstPath,
  isCacheableResponse,
  pruneSupersededAssets,
  extractReferencedAssets,
  createFetchHandler,
} = require("./sw.js");

test("CACHE_NAME ties to ffmpeg-core-st tag and SHELL_ASSETS omits 29.5MB wasm core", () => {
  assert.match(CACHE_NAME, /^stp-v\d+-st-core-v\d+$/);
  const fetchScript = fs.readFileSync(
    path.join(__dirname, "..", "scripts", "fetch-ffmpeg-core.sh"),
    "utf8"
  );
  const tagMatch = fetchScript.match(/^TAG="([^"]+)"/m);
  assert.ok(tagMatch, "scripts/fetch-ffmpeg-core.sh must define TAG=\"...\"");
  assert.ok(
    CACHE_NAME.endsWith(`-${tagMatch[1]}`),
    `sw.js CACHE_NAME (${CACHE_NAME}) must end with -${tagMatch[1]} from scripts/fetch-ffmpeg-core.sh`
  );
  assert.ok(SHELL_ASSETS.includes("./"));
  assert.ok(SHELL_ASSETS.includes("manifest.webmanifest"));
  assert.ok(!SHELL_ASSETS.some((p) => p.includes("ffmpeg-core-st")));
});

test("isCacheFirstPath classifies immutable/heavy assets vs unhashed app shell", () => {
  assert.equal(isCacheFirstPath("/StickerProcess/ffmpeg-core-st.wasm"), true);
  assert.equal(isCacheFirstPath("/StickerProcess/ffmpeg-core-st.js"), true);
  assert.equal(isCacheFirstPath("/StickerProcess/assets/StickerProcess-abc123.wasm"), true);
  assert.equal(isCacheFirstPath("/StickerProcess/assets/dioxus-xyz.js"), true);

  // Unhashed wrappers & glue must use network-first so updates aren't permanently stale
  assert.equal(isCacheFirstPath("/StickerProcess/ffmpeg.js"), false);
  assert.equal(isCacheFirstPath("/StickerProcess/814.ffmpeg.js"), false);
  assert.equal(isCacheFirstPath("/StickerProcess/webm-muxer.js"), false);
  assert.equal(isCacheFirstPath("/StickerProcess/"), false);
  assert.equal(isCacheFirstPath("/StickerProcess/index.html"), false);
  assert.equal(isCacheFirstPath("/StickerProcess/ffmpeg-engine.js"), false);
  assert.equal(isCacheFirstPath("/StickerProcess/webcodecs-engine.js"), false);
});

test("pruneSupersededAssets removes old hashed bundles while keeping current and unrelated entries", async () => {
  const store = new Map([
    ["https://app.test/StickerProcess/assets/StickerProcess-oldhash1.wasm", "old-wasm"],
    ["https://app.test/StickerProcess/assets/StickerProcess-newhash2.wasm", "new-wasm"],
    ["https://app.test/StickerProcess/assets/StickerProcess-oldhash1.js", "old-js"],
    ["https://app.test/StickerProcess/ffmpeg-core-st.wasm", "core"],
  ]);
  const cache = {
    async keys() { return Array.from(store.keys(), (url) => ({ url })); },
    async delete(req) { store.delete(req.url); },
  };
  await pruneSupersededAssets(
    cache,
    "https://app.test/StickerProcess/assets/StickerProcess-newhash2.wasm"
  );
  assert.deepEqual(Array.from(store.keys()).sort(), [
    "https://app.test/StickerProcess/assets/StickerProcess-newhash2.wasm",
    "https://app.test/StickerProcess/assets/StickerProcess-oldhash1.js",
    "https://app.test/StickerProcess/ffmpeg-core-st.wasm",
  ]);
});

test("extractReferencedAssets finds hashed bundle URLs from index HTML", () => {
  const html = `
    <link rel="preload" href="/StickerProcess/assets/StickerProcess-abc1234.wasm">
    <script type="module" src="/StickerProcess/assets/StickerProcess-abc1234.js"></script>
    <link rel="stylesheet" href="/StickerProcess/assets/main-def5678.css">
    <script src="ffmpeg-engine.js"></script>
  `;
  const refs = extractReferencedAssets(html, "https://app.test/StickerProcess/");
  assert.deepEqual(refs, [
    "https://app.test/StickerProcess/assets/StickerProcess-abc1234.wasm",
    "https://app.test/StickerProcess/assets/StickerProcess-abc1234.js",
    "https://app.test/StickerProcess/assets/main-def5678.css",
  ]);
});

test("isCacheableResponse rejects errors, opaque, and HTML SPA fallback for non-nav assets", () => {
  const mkRes = ({ ok = true, type = "basic", contentType = "application/wasm" } = {}) => ({
    ok,
    type,
    headers: { get: (k) => (k.toLowerCase() === "content-type" ? contentType : null) },
  });

  assert.equal(
    isCacheableResponse({ mode: "cors", url: "https://example.com/ffmpeg-core-st.wasm" }, mkRes()),
    true
  );
  assert.equal(
    isCacheableResponse({ mode: "cors", url: "https://example.com/ffmpeg-core-st.wasm" }, mkRes({ ok: false })),
    false
  );
  assert.equal(
    isCacheableResponse({ mode: "cors", url: "https://example.com/ffmpeg-core-st.wasm" }, mkRes({ type: "opaque" })),
    false
  );
  assert.equal(
    isCacheableResponse(
      { mode: "cors", url: "https://example.com/ffmpeg-core-st.wasm" },
      { ...mkRes(), status: 206 }
    ),
    false
  );
  assert.equal(
    isCacheableResponse(
      { mode: "cors", url: "https://example.com/ffmpeg-core-st.wasm" },
      mkRes({ contentType: "text/html; charset=utf-8" })
    ),
    false
  );
  assert.equal(
    isCacheableResponse(
      { mode: "navigate", url: "https://example.com/StickerProcess/" },
      mkRes({ contentType: "text/html; charset=utf-8" })
    ),
    true
  );
});

test("createFetchHandler serves cache-first hits without hitting network and falls back offline", async () => {
  const store = new Map();
  const cachesApi = {
    async open() {
      return {
        async match(req) {
          const key = typeof req === "string" ? req : req.url;
          return store.get(key) || undefined;
        },
        async put(req, res) {
          const key = typeof req === "string" ? req : req.url;
          store.set(key, res);
        },
      };
    },
  };

  let fetches = 0;
  let online = true;
  const fetchFn = async (req) => {
    fetches++;
    if (!online) throw new Error("offline");
    const isHtml = req.url.endsWith("/");
    return {
      ok: true,
      type: "basic",
      body: `live:${req.url}`,
      headers: { get: () => (isHtml ? "text/html" : "application/wasm") },
      clone() {
        return { ...this };
      },
    };
  };

  const handler = createFetchHandler({
    cachesApi,
    fetchFn,
    selfOrigin: "https://app.test",
  });

  const runEvent = async (request) => {
    let promise;
    handler({
      request,
      respondWith(p) {
        promise = p;
      },
    });
    return promise;
  };

  // First WASM core fetch populates cache; second hit stays offline from network.
  const coreReq = { method: "GET", mode: "cors", url: "https://app.test/StickerProcess/ffmpeg-core-st.wasm" };
  await runEvent(coreReq);
  await runEvent(coreReq);
  assert.equal(fetches, 1);

  // Navigation uses network-first when online, then falls back to cached response offline.
  const navReq = { method: "GET", mode: "navigate", url: "https://app.test/StickerProcess/" };
  const liveNav = await runEvent(navReq);
  assert.equal(liveNav.body, "live:https://app.test/StickerProcess/");
  assert.equal(fetches, 2);

  online = false;
  const offlineNav = await runEvent(navReq);
  assert.equal(offlineNav.body, "live:https://app.test/StickerProcess/");
});

test("createFetchHandler ignores non-GET/cross-origin requests and rejects uncached offline fetches", async () => {
  const store = new Map();
  const cachesApi = {
    async open() {
      return {
        async match(req) {
          const key = typeof req === "string" ? req : req.url;
          return store.get(key) || undefined;
        },
        async put(req, res) {
          const key = typeof req === "string" ? req : req.url;
          store.set(key, res);
        },
      };
    },
  };

  let fetches = 0;
  const handler = createFetchHandler({
    cachesApi,
    fetchFn: async () => {
      fetches += 1;
      throw new Error("offline");
    },
    selfOrigin: "https://app.test",
  });

  // 非 GET 与跨源请求不得调用 respondWith
  for (const request of [
    { method: "POST", mode: "cors", url: "https://app.test/api" },
    { method: "GET", mode: "cors", url: "https://cdn.other.test/a.js" },
  ]) {
    let responded = false;
    handler({
      request,
      respondWith() { responded = true; },
    });
    assert.equal(responded, false);
  }
  assert.equal(fetches, 0);

  // 未缓存的非导航资源离线时应透传网络错误
  let offlinePromise;
  handler({
    request: { method: "GET", mode: "cors", url: "https://app.test/StickerProcess/ffmpeg-engine.js" },
    respondWith(p) { offlinePromise = p; },
  });
  await assert.rejects(() => offlinePromise, /offline/);

  // 离线导航命中 "./" app shell 兜底
  store.set("./", { ok: true, body: "cached-shell" });
  let navPromise;
  handler({
    request: { method: "GET", mode: "navigate", url: "https://app.test/StickerProcess/subroute" },
    respondWith(p) { navPromise = p; },
  });
  assert.equal((await navPromise).body, "cached-shell");
});

test("createFetchHandler still returns live responses when cache.put throws QuotaExceededError", async () => {
  const cachesApi = {
    async open() {
      return {
        async match() { return undefined; },
        async put() { throw new Error("QuotaExceededError"); },
      };
    },
  };
  const fetchFn = async (req) => ({
    ok: true,
    status: 200,
    type: "basic",
    body: `live:${req.url}`,
    headers: { get: () => (req.mode === "navigate" ? "text/html" : "application/wasm") },
    clone() { return { ...this }; },
  });
  const handler = createFetchHandler({
    cachesApi,
    fetchFn,
    selfOrigin: "https://app.test",
  });
  const runEvent = async (request) => {
    let promise;
    handler({ request, respondWith(p) { promise = p; } });
    return promise;
  };

  // Cache-first path must not fail when cache.put throws
  const coreRes = await runEvent({
    method: "GET",
    mode: "cors",
    url: "https://app.test/StickerProcess/ffmpeg-core-st.wasm",
  });
  assert.equal(coreRes.body, "live:https://app.test/StickerProcess/ffmpeg-core-st.wasm");

  // Network-first path must return the live response instead of falling into catch
  const navRes = await runEvent({
    method: "GET",
    mode: "navigate",
    url: "https://app.test/StickerProcess/",
  });
  assert.equal(navRes.body, "live:https://app.test/StickerProcess/");
});
