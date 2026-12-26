const assert = require("node:assert/strict");
const fs = require("node:fs");
const test = require("node:test");

const source = fs.readFileSync("assets/ffmpeg-engine.js", "utf8");

// 浏览器桩：返回可供断言的共享状态（实例/blob URL/撤销/下载次数）。
function fakeBrowser({ loadFails = 0 } = {}) {
  const state = { instances: [], objectUrls: [], revoked: [], fetches: 0 };
  let loads = 0;

  class FakeFFmpeg {
    constructor() {
      this.terminated = false;
      this.coreURL = null;
      this.wasmURL = null;
      this.deleted = [];
      state.instances.push(this);
    }
    async load({ coreURL, wasmURL }) {
      assert.match(coreURL, /^blob:/);
      assert.match(wasmURL, /^blob:/);
      if (loads++ < loadFails) throw new Error("core load failed");
      this.coreURL = coreURL;
      this.wasmURL = wasmURL;
    }
    async writeFile(name) {
      if (this.terminated) throw new Error("terminated instance reused");
      this.written = name;
    }
    async exec(args) {
      this.lastArgs = args;
      return 0;
    }
    async readFile() { return new Uint8Array([1]); }
    on() {}
    off() {}
    async deleteFile(name) { this.deleted.push(name); }
    terminate() { this.terminated = true; }
  }

  global.window = global;
  global.location = { href: "http://localhost/index.html" };
  global.FFmpegWASM = { FFmpeg: FakeFFmpeg };
  global.fetch = async () => {
    state.fetches += 1;
    return new Response(new Uint8Array([1]), {
      status: 200,
      headers: { "Content-Length": "1" },
    });
  };
  URL.createObjectURL = () => {
    const url = `blob:test-${state.objectUrls.length + 1}`;
    state.objectUrls.push(url);
    return url;
  };
  URL.revokeObjectURL = (url) => state.revoked.push(url);

  (0, eval)(source);
  return state;
}

test("cancel drops the poisoned instance but keeps the downloaded core", async () => {
  const s = fakeBrowser();
  while (!global.stickerFfmpegReady) await new Promise((resolve) => setTimeout(resolve, 0));

  await global.stickerFfmpegReady(() => {});
  assert.deepEqual(
    { instances: s.instances.length, fetches: s.fetches, objectUrls: s.objectUrls.length, revoked: s.revoked.length },
    { instances: 1, fetches: 2, objectUrls: 2, revoked: 0 },
    "first load downloads core js + wasm once and keeps both Blob URLs for reuse",
  );

  global.stickerFfmpegCancel();
  const vf = "scale=512:512:force_original_aspect_ratio=decrease:flags=lanczos";
  const out = await global.stickerFfmpegTranscode(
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
  await global.stickerFfmpegTranscode(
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
  const s = fakeBrowser({ loadFails: 1 });
  while (!global.stickerFfmpegReady) await new Promise((resolve) => setTimeout(resolve, 0));

  await assert.rejects(() => global.stickerFfmpegReady(() => {}), /core load failed/);
  assert.deepEqual(s.revoked, s.objectUrls, "a failed load must release its Blob URLs");

  await global.stickerFfmpegReady(() => {});
  assert.equal(s.fetches, 4, "recovery must re-download the discarded core");
  assert.equal(s.objectUrls.length, 4);
  assert.equal(s.instances.length, 2);
});

test("uses fixed safe virtual FS input names without colliding with out.webm", async () => {
  const s = fakeBrowser();
  while (!global.stickerFfmpegReady) await new Promise((resolve) => setTimeout(resolve, 0));

  for (const [raw, expected] of [
    ["out.webm", "in.webm"],
    ["-flag.gif", "in.gif"],
    ["clip:1.apng", "in.apng"],
  ]) {
    await global.stickerFfmpegTranscode(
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

test("rejects HTTP 404 and HTML SPA fallback without creating Blob URLs", async () => {
  for (const [status, contentType] of [
    [404, "text/plain"],
    [200, "text/html; charset=utf-8"],
  ]) {
    const s = fakeBrowser();
    global.fetch = async () => {
      s.fetches += 1;
      return new Response("not found", {
        status,
        headers: { "Content-Length": "9", "Content-Type": contentType },
      });
    };
    while (!global.stickerFfmpegReady) await new Promise((resolve) => setTimeout(resolve, 0));

    await assert.rejects(() => global.stickerFfmpegReady(() => {}));
    assert.equal(s.objectUrls.length, 0);
    assert.equal(s.instances.length, 0);
  }
});

test("cancel during pending ff.load terminates late worker and keeps cached coreUrls", async () => {
  const s = fakeBrowser();
  const requested = [];
  global.location = { href: "http://localhost/StickerProcess/?x=a/b#/c/d" };
  global.fetch = async (url) => {
    requested.push(url);
    s.fetches += 1;
    return new Response(new Uint8Array([1]), {
      status: 200,
      headers: { "Content-Length": "1", "Content-Type": "application/wasm" },
    });
  };

  let resolveFirstLoad;
  const origLoad = global.FFmpegWASM.FFmpeg.prototype.load;
  let loadCalls = 0;
  global.FFmpegWASM.FFmpeg.prototype.load = function (opts) {
    loadCalls += 1;
    if (loadCalls === 1) {
      this.coreURL = opts.coreURL;
      this.wasmURL = opts.wasmURL;
      return new Promise((res) => { resolveFirstLoad = res; });
    }
    return origLoad.call(this, opts);
  };

  while (!global.stickerFfmpegReady) await new Promise((resolve) => setTimeout(resolve, 0));
  const pending = global.stickerFfmpegReady(() => {});
  while (!resolveFirstLoad) await new Promise((resolve) => setTimeout(resolve, 2));

  global.stickerFfmpegCancel();
  resolveFirstLoad();
  await assert.rejects(() => pending, /cancelled/);
  assert.equal(s.instances[0].terminated, true, "late-resolving cancelled worker must be terminated");
  assert.equal(s.revoked.length, 0, "valid coreUrls should remain cached after cancel");

  await global.stickerFfmpegReady(() => {});
  assert.equal(s.fetches, 2, "must reuse cached coreUrls instead of re-fetching");
  assert.deepEqual(requested, [
    "http://localhost/StickerProcess/ffmpeg-core-st.js",
    "http://localhost/StickerProcess/ffmpeg-core-st.wasm",
  ]);
});
