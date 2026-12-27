const assert = require("node:assert/strict");
const fs = require("node:fs");
const test = require("node:test");
const vm = require("node:vm");

const source = fs.readFileSync("assets/ffmpeg-engine.js", "utf8");

// 隔离的浏览器 VM 沙箱：每次测试独立上下文，避免 global 污染与跨测试串扰。
function createSandbox({ loadFails = 0, execCode = 0, href = "http://localhost/index.html", fetchImpl } = {}) {
  const state = { instances: [], objectUrls: [], revoked: [], fetches: 0 };
  let loads = 0;

  class FakeFFmpeg {
    constructor() {
      this.terminated = false;
      this.coreURL = null;
      this.wasmURL = null;
      this.deleted = [];
      this.listeners = new Map();
      state.instances.push(this);
    }
    async load({ coreURL, wasmURL }) {
      assert.match(coreURL, /^blob:/);
      assert.match(wasmURL, /^blob:/);
      if (loads++ < loadFails) throw new Error("core load failed");
      this.coreURL = coreURL;
      this.wasmURL = wasmURL;
    }
    async writeFile(name, data) {
      if (this.terminated) throw new Error("terminated instance reused");
      this.written = name;
      this.writtenBytes = data;
    }
    async exec(args) {
      this.lastArgs = args;
      return execCode;
    }
    async readFile() { return new Uint8Array([1]); }
    on(event, fn) {
      if (!this.listeners.has(event)) this.listeners.set(event, new Set());
      this.listeners.get(event).add(fn);
    }
    off(event, fn) {
      this.listeners.get(event)?.delete(fn);
    }
    async deleteFile(name) { this.deleted.push(name); }
    terminate() { this.terminated = true; }
  }

  class FakeURL extends URL {
    static createObjectURL() {
      const url = `blob:test-${state.objectUrls.length + 1}`;
      state.objectUrls.push(url);
      return url;
    }
    static revokeObjectURL(url) {
      state.revoked.push(url);
    }
  }

  const sandbox = {
    AbortController,
    Blob,
    Response,
    URL: FakeURL,
    setTimeout,
    clearTimeout,
    location: { href },
    FFmpegWASM: { FFmpeg: FakeFFmpeg },
    fetch: fetchImpl || (async () => {
      state.fetches += 1;
      return new Response(new Uint8Array([1]), {
        status: 200,
        headers: { "Content-Length": "1" },
      });
    }),
  };
  sandbox.window = sandbox;
  vm.createContext(sandbox);
  vm.runInContext(source, sandbox);
  assert.equal(typeof sandbox.stickerFfmpegReady, "function");
  return { w: sandbox, state, FakeFFmpeg };
}

test("cancel drops the poisoned instance but keeps the downloaded core", async () => {
  const { w, state: s } = createSandbox();

  await w.stickerFfmpegReady(() => {});
  assert.deepEqual(
    { instances: s.instances.length, fetches: s.fetches, objectUrls: s.objectUrls.length, revoked: s.revoked.length },
    { instances: 1, fetches: 2, objectUrls: 2, revoked: 0 },
    "first load downloads core js + wasm once and keeps both Blob URLs for reuse",
  );

  w.stickerFfmpegCancel();
  const vf = "scale=512:512:force_original_aspect_ratio=decrease:flags=lanczos";
  const out = await w.stickerFfmpegTranscode(
    new Uint8Array([1]).buffer,
    "retry.gif",
    1000,
    26,
    1500,
    0,
    "yuva420p",
    "",
    vf,
    () => {},
  );

  assert.equal(out.byteLength, 1);
  assert.equal(s.instances.length, 2, "retry must create a fresh FFmpeg instance");
  assert.equal(s.instances[0].terminated, true, "cancelled instance must be terminated");
  assert.equal(s.fetches, 2, "cached core must not be re-downloaded after cancel");
  assert.equal(s.objectUrls.length, 2, "cached core must not be re-encoded into new Blob URLs");
  assert.equal(s.instances[1].coreURL, s.instances[0].coreURL);
  assert.equal(s.instances[1].wasmURL, s.instances[0].wasmURL);
  assert.equal(s.revoked.length, 0, "core Blob URLs stay alive until a load failure poisons them");
  const vfIdx = s.instances[1].lastArgs.indexOf("-vf");
  assert.notEqual(vfIdx, -1, "non-empty vf must pass -vf to ffmpeg");
  assert.equal(s.instances[1].lastArgs[vfIdx + 1], vf);
  assert.equal(s.instances[1].lastArgs[s.instances[1].lastArgs.indexOf("-crf") + 1], "26");
  assert.equal(s.instances[1].lastArgs[s.instances[1].lastArgs.indexOf("-bufsize") + 1], "1500");

  // 空 vf（0×0 原分辨率）必须省略 -vf
  await w.stickerFfmpegTranscode(
    new Uint8Array([1]).buffer,
    "orig.gif",
    1000,
    26,
    1500,
    0,
    "yuva420p",
    "",
    "",
    () => {},
  );
  assert.equal(s.instances[1].lastArgs.includes("-vf"), false, "empty vf must omit -vf");
});

test("a failed core load revokes both Blob URLs and re-downloads next time", async () => {
  const { w, state: s } = createSandbox({ loadFails: 1 });

  await assert.rejects(() => w.stickerFfmpegReady(() => {}), /core load failed/);
  assert.deepEqual(s.revoked, s.objectUrls, "a failed load must release its Blob URLs");

  await w.stickerFfmpegReady(() => {});
  assert.equal(s.fetches, 4, "recovery must re-download the discarded core");
  assert.equal(s.objectUrls.length, 4);
  assert.equal(s.instances.length, 2);
});

test("uses fixed safe virtual FS input names without colliding with out.webm", async () => {
  const { w, state: s } = createSandbox();

  for (const [raw, expected] of [
    ["out.webm", "in.webm"],
    ["-flag.gif", "in.gif"],
    ["clip:1.apng", "in.apng"],
  ]) {
    await w.stickerFfmpegTranscode(
      new Uint8Array([1]).buffer,
      raw,
      1000,
      26,
      1500,
      0,
      "yuva420p",
      "",
      "",
      () => {},
    );
    const inst = s.instances[0];
    assert.equal(inst.written, expected);
    const idx = inst.lastArgs.indexOf("-i");
    assert.notEqual(idx, -1);
    assert.equal(inst.lastArgs[idx + 1], expected);
    assert.deepEqual(inst.deleted.slice(-2), [expected, "out.webm"]);
  }
});

test("passes webm decoder before -i, emits -r for fps, and cleans up on non-zero exit", async () => {
  const { w, state: s } = createSandbox({ execCode: 1 });

  await assert.rejects(
    () =>
      w.stickerFfmpegTranscode(
        new Uint8Array([1]).buffer,
        "alpha.webm",
        1000,
        26,
        1500,
        15,
        "yuva420p",
        "libvpx-vp9",
        "",
        () => {},
      ),
    /ffmpeg exited 1/,
  );

  const inst = s.instances[0];
  const args = inst.lastArgs;
  const inputIdx = args.indexOf("-i");
  assert.equal(args[0], "-c:v");
  assert.equal(args[1], "libvpx-vp9");
  assert.ok(inputIdx > 1, "input decoder must precede -i");
  const fpsIdx = args.indexOf("-r");
  assert.notEqual(fpsIdx, -1);
  assert.equal(args[fpsIdx + 1], "15");
  assert.equal(inst.listeners.get("progress")?.size ?? 0, 0, "progress listener must be removed in finally");
  assert.deepEqual(inst.deleted, ["in.webm", "out.webm"], "virtual FS files must be cleaned up on failure");
});

test("rejects HTTP 404 and HTML SPA fallback without creating Blob URLs", async () => {
  for (const [status, contentType] of [
    [404, "text/plain"],
    [200, "text/html; charset=utf-8"],
  ]) {
    const { w, state: s } = createSandbox({
      fetchImpl: async () => {
        s.fetches += 1;
        return new Response("not found", {
          status,
          headers: { "Content-Length": "9", "Content-Type": contentType },
        });
      },
    });

    await assert.rejects(() => w.stickerFfmpegReady(() => {}));
    assert.equal(s.objectUrls.length, 0);
    assert.equal(s.instances.length, 0);
  }
});

test("cancel during core fetch aborts download and revokes partial Blob URLs", async () => {
  let fetchCount = 0;
  let onWasmFetchStarted;
  const wasmFetchStarted = new Promise((r) => { onWasmFetchStarted = r; });

  const { w, state: s } = createSandbox({
    fetchImpl: async (_url, { signal } = {}) => {
      fetchCount += 1;
      s.fetches += 1;
      if (fetchCount === 1) {
        return new Response(new Uint8Array([1]), {
          status: 200,
          headers: { "Content-Length": "1", "Content-Type": "text/javascript" },
        });
      }
      onWasmFetchStarted();
      return new Promise((_res, rej) => {
        signal.addEventListener("abort", () => rej(signal.reason || new Error("aborted")), { once: true });
      });
    },
  });

  const pending = w.stickerFfmpegReady(() => {});
  await wasmFetchStarted;
  w.stickerFfmpegCancel();

  await assert.rejects(() => pending, /cancelled/);
  assert.equal(s.objectUrls.length, 1, "first core js blob URL was created before cancel");
  assert.deepEqual(s.revoked, s.objectUrls, "partial Blob URL must be revoked on fetch cancel");
  assert.equal(s.instances.length, 0);
});

test("cancel during pending ff.load terminates late worker and keeps cached coreUrls", async () => {
  const requested = [];
  const { w, state: s, FakeFFmpeg } = createSandbox({
    href: "http://localhost/StickerProcess/?x=a/b#/c/d",
    fetchImpl: async (url) => {
      requested.push(url);
      s.fetches += 1;
      return new Response(new Uint8Array([1]), {
        status: 200,
        headers: { "Content-Length": "1", "Content-Type": "application/wasm" },
      });
    },
  });

  let firstLoadStarted = false;
  let capturedSignal = null;
  const origLoad = FakeFFmpeg.prototype.load;
  let loadCalls = 0;
  FakeFFmpeg.prototype.load = function (opts, extra) {
    loadCalls += 1;
    if (loadCalls === 1) {
      this.coreURL = opts.coreURL;
      this.wasmURL = opts.wasmURL;
      capturedSignal = extra?.signal ?? null;
      firstLoadStarted = true;
      return new Promise(() => {}); // intentionally hangs forever unless aborted
    }
    return origLoad.call(this, opts);
  };

  const pending = w.stickerFfmpegReady(() => {});
  while (!firstLoadStarted) await new Promise((resolve) => setTimeout(resolve, 2));

  w.stickerFfmpegCancel();
  await assert.rejects(() => pending, /cancelled/);
  assert.ok(capturedSignal && capturedSignal.aborted, "ff.load must receive AbortSignal");
  assert.equal(s.instances[0].terminated, true, "in-flight worker must be terminated immediately");
  assert.equal(s.revoked.length, 0, "valid coreUrls should remain cached after cancel");

  await w.stickerFfmpegReady(() => {});
  assert.equal(s.fetches, 2, "must reuse cached coreUrls instead of re-fetching");
  assert.deepEqual(requested, [
    "http://localhost/StickerProcess/ffmpeg-core-st.js",
    "http://localhost/StickerProcess/ffmpeg-core-st.wasm",
  ]);
});

test("copies WASM-backed input bytes synchronously before awaiting loadCore", async () => {
  const { w, state: s } = createSandbox();
  const backing = new Uint8Array([10, 20, 30, 40]);
  const promise = w.stickerFfmpegTranscode(
    backing,
    "clip.gif",
    500000,
    26,
    750000,
    0,
    "yuva420p",
    "",
    "",
    () => {},
  );
  // Mutate the caller's view immediately (simulating WASM linear memory growth / reuse)
  backing.fill(0);
  await promise;
  assert.ok(s.instances[0].writtenBytes, "expected writtenBytes capture");
  assert.deepEqual(Array.from(s.instances[0].writtenBytes), [10, 20, 30, 40]);
});

test("filters non-finite progress values and clamps out-of-range updates", async () => {
  const { w, FakeFFmpeg } = createSandbox();
  const origExec = FakeFFmpeg.prototype.exec;
  FakeFFmpeg.prototype.exec = async function (args) {
    const fns = this.listeners.get("progress") ?? [];
    for (const p of [NaN, Infinity, -Infinity, -0.5, 0.42, 1.8]) {
      for (const fn of fns) fn({ progress: p });
    }
    return origExec.call(this, args);
  };

  const seen = [];
  await w.stickerFfmpegTranscode(
    new Uint8Array([1]).buffer,
    "clip.gif",
    500000,
    26,
    750000,
    0,
    "yuva420p",
    "",
    "",
    (pct) => seen.push(pct),
  );
  assert.deepEqual(seen, [0, 0.42, 1]);
});
