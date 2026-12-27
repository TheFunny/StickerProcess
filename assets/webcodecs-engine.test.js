const assert = require("node:assert/strict");
const fs = require("node:fs");
const test = require("node:test");
const vm = require("node:vm");

const source = fs.readFileSync("assets/webcodecs-engine.js", "utf8");

// 跨 VM realm 的普通对象/数组原型与主上下文不同，`assert/strict` 比较前归一到主上下文。
const plain = (v) => structuredClone(v);

// 隔离的浏览器 VM 沙箱：每次测试按需注入 Web API 桩，彻底杜绝 global 串扰。
function createSandbox(overrides = {}) {
  class FakeURL extends URL {
    static createObjectURL() { return "blob:fake"; }
    static revokeObjectURL() {}
  }

  const sandbox = {
    Blob,
    Response,
    URL: FakeURL,
    setTimeout,
    clearTimeout,
    location: { href: "http://localhost/index.html" },
    ...overrides,
  };
  sandbox.window = sandbox;
  vm.createContext(sandbox);
  vm.runInContext(source, sandbox);
  return sandbox;
}

test("native probe sums every GIF frame and closes ImageDecoder", async () => {
  let decodedFrames = 0;
  let closed = 0;
  const w = createSandbox({
    ImageDecoder: class {
      constructor() {
        this.tracks = {
          ready: Promise.resolve(),
          selectedTrack: { frameCount: 1000 },
        };
      }
      async decode() {
        decodedFrames += 1;
        return { image: { duration: 1000, close() {} } };
      }
      close() { closed += 1; }
    },
  });

  const result = await w.stickerNativeProbe("long.gif", new Uint8Array([0]).buffer);

  assert.equal(decodedFrames, 1000);
  assert.equal(closed, 1);
  assert.ok(Math.abs(result.duration - 1) < 1e-9);
});

test("native probe sums APNG frame delays, flags apng, and closes decoder", async () => {
  const delays = [1e6, 3e6, 0.5e6];
  let closed = 0;
  const w = createSandbox({
    ImageDecoder: class {
      constructor() {
        this.tracks = {
          ready: Promise.resolve(),
          selectedTrack: { frameCount: delays.length },
        };
      }
      async decode({ frameIndex }) {
        return { image: { duration: delays[frameIndex], close() {} } };
      }
      close() { closed += 1; }
    },
  });

  const result = await w.stickerNativeProbe("anim.apng", new Uint8Array([0]).buffer);

  assert.equal(result.apng, true);
  assert.equal(closed, 1);
  assert.ok(Math.abs(result.duration - 4.5) < 1e-9);
});

test("native probe leaves static png duration at 0", async () => {
  let closed = 0;
  const w = createSandbox({
    ImageDecoder: class {
      constructor() {
        this.tracks = { ready: Promise.resolve(), selectedTrack: { frameCount: 1 } };
      }
      async decode() {
        throw new Error("static png must not decode frames");
      }
      close() { closed += 1; }
    },
  });

  const result = await w.stickerNativeProbe("still.png", new Uint8Array([0]).buffer);

  assert.equal(closed, 1);
  assert.deepEqual(plain(result), { duration: 0, apng: false });
});

test("compatibility assets include the ffmpeg glue and handle slash in query/hash", async () => {
  const requested = [];
  const w = createSandbox({
    location: { href: "http://localhost/StickerProcess/?foo=a/b#/x/y" },
    fetch: async (url, options) => {
      requested.push({ url, method: options.method });
      return new Response(null, {
        status: 200,
        headers: { "Content-Length": "1", "Content-Type": "text/javascript" },
      });
    },
  });

  const result = await w.stickerCompatAssets();

  assert.deepEqual(plain(result.ffmpegMissing), []);
  assert.ok(requested.some(({ url }) => url === "http://localhost/StickerProcess/ffmpeg-engine.js"));
});

test("stickerWebcodecsProbeSupport reports capability details and vp9 support", async () => {
  class FakeVideoElement {}
  FakeVideoElement.prototype.requestVideoFrameCallback = () => {};
  class FakeOffscreenCanvas {}
  FakeOffscreenCanvas.prototype.convertToBlob = async () => new Blob();

  const full = createSandbox({
    VideoEncoder: { isConfigSupported: async () => ({ supported: true }) },
    WebMMuxer: {},
    HTMLVideoElement: FakeVideoElement,
    ImageDecoder: class {},
    OffscreenCanvas: FakeOffscreenCanvas,
  });
  assert.deepEqual(plain(await full.stickerWebcodecsProbeSupport()), {
    videoEncoder: true,
    muxer: true,
    rvfc: true,
    imageDecoder: true,
    offscreenCanvas: true,
    vp9_8bit: true,
  });

  // 缺 VideoEncoder/rVFC/ImageDecoder/OffscreenCanvas 时各项准确报 false
  const minimal = createSandbox({});
  assert.deepEqual(plain(await minimal.stickerWebcodecsProbeSupport()), {
    videoEncoder: false,
    muxer: false,
    rvfc: false,
    imageDecoder: false,
    offscreenCanvas: false,
    vp9_8bit: false,
  });
});

test("image transcode upscales small inputs, handles 0, keeps odd dimensions, and closes decoder", async () => {
  let canvasSize = null;
  let closed = 0;
  let imgDims = { w: 200, h: 100 };
  const w = createSandbox({
    ImageDecoder: class {
      constructor() { this.tracks = { ready: Promise.resolve() }; }
      async decode() {
        return { image: { displayWidth: imgDims.w, displayHeight: imgDims.h, close() {} } };
      }
      close() { closed += 1; }
    },
    OffscreenCanvas: class {
      constructor(width, height) { canvasSize = { w: width, h: height }; }
      getContext() { return { drawImage() {} }; }
      async convertToBlob() { return { async arrayBuffer() { return new Uint8Array([1]).buffer; } }; }
    },
  });

  const bytes = new Uint8Array([1]).buffer;

  await w.stickerWebcodecsTranscode(bytes, "small.png", 0, 0, "image", 512, 512, () => {});
  assert.deepEqual(canvasSize, { w: 512, h: 256 }, "small image must upscale to fit 512x512");

  await w.stickerWebcodecsTranscode(bytes, "w.png", 0, 0, "image", 512, 0, () => {});
  assert.deepEqual(canvasSize, { w: 512, h: 256 }, "width-only scaling");

  await w.stickerWebcodecsTranscode(bytes, "h.png", 0, 0, "image", 0, 512, () => {});
  assert.deepEqual(canvasSize, { w: 1024, h: 512 }, "height-only scaling");

  imgDims = { w: 101, h: 73 };
  await w.stickerWebcodecsTranscode(bytes, "odd.png", 0, 0, "image", 0, 0, () => {});
  assert.deepEqual(canvasSize, { w: 101, h: 73 }, "0x0 image keeps exact odd dimensions");
  assert.equal(closed, 4);
});

test("video transcode enforces fps, reuses OffscreenCanvas, and waits for in-flight final frame on onended", async () => {
  let canvasesCreated = 0;
  const encodedTimestamps = [];
  let flushed = false;
  let videoEl = null;
  const rvfcs = [];

  class FakeVideoElement {
    constructor() {
      this.videoWidth = 100;
      this.videoHeight = 100;
      this.duration = 0.2;
      videoEl = this;
      setTimeout(() => { this.onloadedmetadata?.(); }, 0);
    }
    requestVideoFrameCallback(cb) { rvfcs.push(cb); }
    play() { return Promise.resolve(); }
    removeAttribute() {}
    load() {}
  }

  const w = createSandbox({
    document: { createElement: () => new FakeVideoElement() },
    OffscreenCanvas: class {
      constructor() { canvasesCreated += 1; }
      getContext() { return { clearRect() {}, drawImage() {} }; }
    },
    createImageBitmap: async () => {
      await new Promise((r) => setTimeout(r, 15));
      return { close() {} };
    },
    VideoFrame: class {
      constructor(_src, opts) { this.timestamp = opts.timestamp; }
      close() {}
    },
    VideoEncoder: class {
      static async isConfigSupported() { return { supported: true }; }
      constructor(init) { this.output = init.output; this.encodeQueueSize = 0; }
      configure() {}
      encode(vf) {
        assert.equal(flushed, false, "must not flush before in-flight final frame encodes");
        encodedTimestamps.push(vf.timestamp);
      }
      async flush() { flushed = true; }
      close() { this.state = "closed"; }
    },
    WebMMuxer: {
      ArrayBufferTarget: class { constructor() { this.buffer = new Uint8Array([9, 9]).buffer; } },
      Muxer: class {
        constructor(opts) { this.target = opts.target; }
        addVideoChunk() {}
        finalize() {}
      },
    },
  });

  const promise = w.stickerWebcodecsTranscode(
    new Uint8Array([1]).buffer,
    "clip.mp4",
    500000,
    10,
    "video",
    512,
    512,
    () => {},
  );

  while (rvfcs.length === 0) await new Promise((r) => setTimeout(r, 2));
  // 0ms -> encode; 16ms, 33ms -> skipped (< 100ms step); 100ms -> encode (in-flight 15ms)
  rvfcs.shift()(0, { mediaTime: 0 });
  while (rvfcs.length === 0) await new Promise((r) => setTimeout(r, 2));
  rvfcs.shift()(16, { mediaTime: 0.016 });
  while (rvfcs.length === 0) await new Promise((r) => setTimeout(r, 2));
  rvfcs.shift()(33, { mediaTime: 0.033 });
  while (rvfcs.length === 0) await new Promise((r) => setTimeout(r, 2));
  rvfcs.shift()(100, { mediaTime: 0.100 });
  // Fire onended while the 100ms frame is still awaiting createImageBitmap!
  videoEl.onended();

  const out = await promise;
  assert.equal(out.byteLength, 2);
  assert.equal(canvasesCreated, 1, "OffscreenCanvas must be reused across all frames");
  assert.deepEqual(encodedTimestamps, [0, 100000], "fps=10 must skip intermediate 16ms/33ms frames and include final in-flight frame");
  assert.equal(flushed, true);
});

test("stickerWebcodecsCancel aborts active video playback and releases resources", async () => {
  let encoderClosed = 0;
  let revoked = 0;
  let srcRemoved = false;
  const rvfcs = [];

  class FakeURL extends URL {
    static createObjectURL() { return "blob:cancel-mp4"; }
    static revokeObjectURL() { revoked += 1; }
  }

  class FakeVideoElement {
    constructor() {
      this.videoWidth = 100;
      this.videoHeight = 100;
      this.duration = 5.0;
      setTimeout(() => { this.onloadedmetadata?.(); }, 0);
    }
    requestVideoFrameCallback(cb) { rvfcs.push(cb); }
    play() { return Promise.resolve(); }
    removeAttribute(attr) { if (attr === "src") srcRemoved = true; }
    load() {}
  }

  const w = createSandbox({
    URL: FakeURL,
    document: { createElement: () => new FakeVideoElement() },
    OffscreenCanvas: class {
      getContext() { return { clearRect() {}, drawImage() {} }; }
    },
    VideoEncoder: class {
      static async isConfigSupported() { return { supported: true }; }
      configure() {}
      encode() {}
      async flush() {}
      close() { this.state = "closed"; encoderClosed += 1; }
    },
    WebMMuxer: {
      ArrayBufferTarget: class { constructor() { this.buffer = new Uint8Array(0).buffer; } },
      Muxer: class {
        constructor(opts) { this.target = opts.target; }
        addVideoChunk() {}
        finalize() {}
      },
    },
  });

  const pending = w.stickerWebcodecsTranscode(
    new Uint8Array([1]).buffer,
    "long.mp4",
    500000,
    30,
    "video",
    512,
    512,
    () => {},
  );
  while (rvfcs.length === 0) await new Promise((r) => setTimeout(r, 2));

  w.stickerWebcodecsCancel();
  await assert.rejects(() => pending, /cancelled/);
  assert.equal(encoderClosed, 1, "encoder must be closed on cancel");
  assert.equal(revoked, 1, "object URL must be revoked on cancel");
  assert.equal(srcRemoved, true, "video src must be detached on cancel");
});

test("native probe resolves Chrome Infinity duration webm via seek fallback", async () => {
  const w = createSandbox({
    document: {
      createElement: () => {
        let time = 0;
        const el = {
          preload: "",
          duration: Infinity,
          set src(_v) { setTimeout(() => el.onloadedmetadata?.(), 0); },
          get currentTime() { return time; },
          set currentTime(val) {
            if (val > 1e5) {
              time = 2.75;
              el.duration = 2.75;
              setTimeout(() => el.onseeked?.(), 0);
            }
          },
        };
        return el;
      },
    },
  });

  const res = await w.stickerNativeProbe("stream.webm", new Uint8Array([1]).buffer);
  assert.deepEqual(plain(res), { duration: 2.75, apng: false });
});

test("native probe binary GIF parser skips GCT, LCT, extensions, and sub-blocks", async () => {
  const w = createSandbox({});
  // GIF89a with:
  // - 2-color GCT (packed 0x80 -> 6 bytes)
  // - Application extension containing decoy 21 F9 bytes
  // - Frame 1: GCE 50cs (0.5s), 2-color LCT (0x80 -> 6 bytes), LZW sub-block with decoy 21 F9
  // - Frame 2: GCE 0cs (0.1s fallback), no LCT
  const gif = new Uint8Array([
    0x47, 0x49, 0x46, 0x38, 0x39, 0x61, // GIF89a
    1, 0, 1, 0, 0x80, 0, 0,             // LSD (GCT flag=1, size=2 entries)
    0, 0, 0, 255, 255, 255,             // GCT (6 bytes)
    0x21, 0xff, 3, 0x21, 0xf9, 0x04, 0, // Application extension with decoy 21 F9
    0x21, 0xf9, 4, 0, 50, 0, 0, 0,      // GCE: delay = 50cs = 0.5s
    0x2c, 0, 0, 0, 0, 1, 0, 1, 0, 0x80, // Image descriptor 1 (LCT flag=1, 2 entries)
    1, 2, 3, 4, 5, 6,                   // LCT (6 bytes)
    2, 2, 0x21, 0xf9, 0,                // LZW min=2, 1 sub-block containing 21 F9, terminator
    0x21, 0xf9, 4, 0, 0, 0, 0, 0,       // GCE: delay = 0cs -> 0.1s fallback
    0x2c, 0, 0, 0, 0, 1, 0, 1, 0, 0,    // Image descriptor 2
    2, 1, 0x00, 0,                      // LZW data
    0x3b,                               // Trailer
  ]);

  const res = await w.stickerNativeProbe("safari.gif", gif.buffer);
  assert.equal(res.apng, false);
  assert.ok(Math.abs(res.duration - 0.6) < 1e-9, `expected 0.6s, got ${res.duration}`);
});

test("native probe PNG chunk parser handles APNG, zero denominator, single-frame acTL, and static PNG", async () => {
  const w = createSandbox({});
  const chunk = (type, payload) => {
    const out = new Uint8Array(12 + payload.length);
    const view = new DataView(out.buffer);
    view.setUint32(0, payload.length, false);
    for (let i = 0; i < 4; i++) out[4 + i] = type.charCodeAt(i);
    out.set(payload, 8);
    return out;
  };
  const concat = (...arrs) => {
    const out = new Uint8Array(arrs.reduce((n, a) => n + a.length, 0));
    let off = 0;
    for (const a of arrs) { out.set(a, off); off += a.length; }
    return out;
  };
  const sig = new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
  const fctl = (num, den) => {
    const p = new Uint8Array(26);
    const v = new DataView(p.buffer);
    v.setUint16(20, num, false);
    v.setUint16(22, den, false);
    return chunk("fcTL", p);
  };
  const actl = (frames) => {
    const p = new Uint8Array(8);
    new DataView(p.buffer).setUint32(0, frames, false);
    return chunk("acTL", p);
  };

  // delay_den == 0 按 APNG 规范视作 100 -> 25/100 = 0.25s; 总计 0.5 + 0.25 = 0.75s
  const apng = concat(sig, actl(2), fctl(1, 2), fctl(25, 0), chunk("IEND", new Uint8Array(0)));
  const animRes = await w.stickerNativeProbe("anim.png", apng.buffer);
  assert.equal(animRes.apng, true);
  assert.ok(Math.abs(animRes.duration - 0.75) < 1e-9, `expected 0.75s, got ${animRes.duration}`);

  // 单帧 acTL（num_frames == 1）不得判为动画
  const singleFrame = concat(sig, actl(1), fctl(50, 100), chunk("IEND", new Uint8Array(0)));
  assert.deepEqual(plain(await w.stickerNativeProbe("one.png", singleFrame.buffer)), {
    duration: 0,
    apng: false,
  });

  const still = concat(sig, chunk("IHDR", new Uint8Array(13)), chunk("IEND", new Uint8Array(0)));
  assert.deepEqual(plain(await w.stickerNativeProbe("still.png", still.buffer)), {
    duration: 0,
    apng: false,
  });
});

test("image transcode falls back to createImageBitmap and HTMLCanvasElement when ImageDecoder/OffscreenCanvas are missing", async () => {
  let bitmapClosed = 0;
  let canvasDims = null;
  const w = createSandbox({
    createImageBitmap: async () => ({
      width: 1000,
      height: 500,
      close() { bitmapClosed += 1; },
    }),
    document: {
      createElement(tag) {
        assert.equal(tag, "canvas");
        const el = {
          width: 0,
          height: 0,
          getContext() {
            canvasDims = { w: el.width, h: el.height };
            return { drawImage() {} };
          },
          toBlob(cb) {
            cb({ async arrayBuffer() { return new Uint8Array([0x89, 0x50, 0x4e, 0x47]).buffer; } });
          },
        };
        return el;
      },
    },
  });

  const out = await w.stickerWebcodecsTranscode(
    new Uint8Array([1, 2, 3]).buffer,
    "photo.jpg",
    0,
    0,
    "image",
    512,
    512,
    () => {},
  );
  assert.deepEqual(canvasDims, { w: 512, h: 256 });
  assert.equal(bitmapClosed, 1);
  assert.equal(out.byteLength, 4);
});

test("native probe attaches 64x64 thumbnail data URL when canvas is available", async () => {
  let thumbSize = null;
  const w = createSandbox({
    createImageBitmap: async () => ({
      width: 200,
      height: 100,
      close() {},
    }),
    document: {
      createElement(tag) {
        assert.equal(tag, "canvas");
        const el = {
          width: 0,
          height: 0,
          getContext() {
            thumbSize = { w: el.width, h: el.height };
            return { drawImage() {} };
          },
          toDataURL() {
            return "data:image/png;base64,AAAA";
          },
        };
        return el;
      },
    },
  });

  const res = await w.stickerNativeProbe("pic.jpg", new Uint8Array([1, 2, 3]).buffer);
  assert.deepEqual(thumbSize, { w: 64, h: 32 });
  assert.equal(res.thumb, "data:image/png;base64,AAAA");
  assert.equal(res.duration, 0);
  assert.equal(res.apng, false);
});

test("video cancel during createImageBitmap skips closed encoder and encode error still closes VideoFrame", async () => {
  // Case 1: cancel while createImageBitmap is pending must not touch closed encoder or onProgress
  let resolveBmp;
  let encodeCalls = 0;
  let progressCalls = 0;
  const rvfcs = [];
  const w1 = createSandbox({
    document: {
      createElement: () => {
        const el = {
          videoWidth: 100,
          videoHeight: 100,
          duration: 2,
          set src(_v) { setTimeout(() => el.onloadedmetadata?.(), 0); },
          removeAttribute() {},
          load() {},
          play: async () => {},
          requestVideoFrameCallback: (cb) => rvfcs.push(cb),
        };
        return el;
      },
    },
    createImageBitmap: () => new Promise((res) => {
      resolveBmp = () => res({ close() {} });
    }),
    OffscreenCanvas: class {
      getContext() { return { clearRect() {}, drawImage() {} }; }
    },
    VideoFrame: class {
      close() {}
    },
    VideoEncoder: class {
      constructor() { this.state = "configured"; }
      static async isConfigSupported() { return { supported: true }; }
      configure() {}
      encode() { encodeCalls += 1; }
      async flush() {}
      close() { this.state = "closed"; }
    },
    WebMMuxer: {
      ArrayBufferTarget: class { constructor() { this.buffer = new Uint8Array(0).buffer; } },
      Muxer: class {
        constructor(opts) { this.target = opts.target; }
        addVideoChunk() {}
        finalize() {}
      },
    },
  });

  const pending1 = w1.stickerWebcodecsTranscode(
    new Uint8Array([1]).buffer,
    "race.mp4",
    500000,
    30,
    "video",
    512,
    512,
    () => { progressCalls += 1; },
  );
  while (rvfcs.length === 0) await new Promise((r) => setTimeout(r, 2));
  rvfcs.shift()(0, { mediaTime: 0.1 });
  while (!resolveBmp) await new Promise((r) => setTimeout(r, 2));
  w1.stickerWebcodecsCancel();
  await assert.rejects(() => pending1, /cancelled/);
  resolveBmp();
  await new Promise((r) => setTimeout(r, 5));
  assert.equal(encodeCalls, 0, "must not encode after cancel");
  assert.equal(progressCalls, 0, "must not invoke onProgress after cancel");

  // Case 2: encoder.encode() throwing must still close VideoFrame
  let vfClosed = 0;
  const rvfcs2 = [];
  const w2 = createSandbox({
    document: {
      createElement: () => {
        const el = {
          videoWidth: 100,
          videoHeight: 100,
          duration: 2,
          set src(_v) { setTimeout(() => el.onloadedmetadata?.(), 0); },
          removeAttribute() {},
          load() {},
          play: async () => {},
          requestVideoFrameCallback: (cb) => rvfcs2.push(cb),
        };
        return el;
      },
    },
    createImageBitmap: async () => ({ close() {} }),
    OffscreenCanvas: class {
      getContext() { return { clearRect() {}, drawImage() {} }; }
    },
    VideoFrame: class {
      close() { vfClosed += 1; }
    },
    VideoEncoder: class {
      constructor() { this.state = "configured"; }
      static async isConfigSupported() { return { supported: true }; }
      configure() {}
      encode() { throw new Error("encode boom"); }
      async flush() {}
      close() { this.state = "closed"; }
    },
    WebMMuxer: {
      ArrayBufferTarget: class { constructor() { this.buffer = new Uint8Array(0).buffer; } },
      Muxer: class {
        constructor(opts) { this.target = opts.target; }
        addVideoChunk() {}
        finalize() {}
      },
    },
  });

  const pending2 = w2.stickerWebcodecsTranscode(
    new Uint8Array([1]).buffer,
    "boom.mp4",
    500000,
    30,
    "video",
    512,
    512,
    () => {},
  );
  while (rvfcs2.length === 0) await new Promise((r) => setTimeout(r, 2));
  rvfcs2.shift()(0, { mediaTime: 0.1 });
  await assert.rejects(() => pending2, /encode boom/);
  assert.equal(vfClosed, 1, "VideoFrame must be closed even if encoder.encode throws");
});

test("video transcode rejects 0x0 media, propagates backpressure play() failure, and tags unsupported high-level VP9", async () => {
  // 1. 0x0 video must fail clearly instead of NaN dimensions
  const wZero = createSandbox({
    document: {
      createElement: () => {
        const el = {
          videoWidth: 0,
          videoHeight: 0,
          duration: 1,
          set src(_v) { setTimeout(() => el.onloadedmetadata?.(), 0); },
          removeAttribute() {},
          load() {},
        };
        return el;
      },
    },
    WebMMuxer: { ArrayBufferTarget: class {}, Muxer: class {} },
  });
  await assert.rejects(
    () => wZero.stickerWebcodecsTranscode(new Uint8Array([1]).buffer, "audio.mp4", 500000, 0, "video", 512, 512, () => {}),
    /0x0/,
  );

  // 2. Backpressure resume play() failure must reject promptly instead of hanging
  const rvfcs = [];
  let playCalls = 0;
  let enc;
  const wPlay = createSandbox({
    document: {
      createElement: () => {
        const el = {
          videoWidth: 100,
          videoHeight: 100,
          duration: 2,
          set src(_v) { setTimeout(() => el.onloadedmetadata?.(), 0); },
          removeAttribute() {},
          load() {},
          pause() { enc.encodeQueueSize = 0; },
          play: async () => {
            playCalls += 1;
            if (playCalls === 2) throw new Error("autoplay resume denied");
          },
          requestVideoFrameCallback: (cb) => rvfcs.push(cb),
        };
        return el;
      },
    },
    createImageBitmap: async () => ({ close() {} }),
    OffscreenCanvas: class { getContext() { return { clearRect() {}, drawImage() {} }; } },
    VideoFrame: class { close() {} },
    VideoEncoder: class {
      constructor() { this.state = "configured"; this.encodeQueueSize = 10; enc = this; }
      static async isConfigSupported() { return { supported: true }; }
      configure() {}
      encode() {}
      async flush() {}
      close() { this.state = "closed"; }
    },
    WebMMuxer: {
      ArrayBufferTarget: class { constructor() { this.buffer = new Uint8Array(0).buffer; } },
      Muxer: class { constructor(o) { this.target = o.target; } addVideoChunk() {} finalize() {} },
    },
  });
  const pPlay = wPlay.stickerWebcodecsTranscode(new Uint8Array([1]).buffer, "bp.mp4", 500000, 0, "video", 512, 512, () => {});
  while (rvfcs.length === 0) await new Promise((r) => setTimeout(r, 2));
  rvfcs.shift()(0, { mediaTime: 0.1 });
  await assert.rejects(() => pPlay, /autoplay resume denied/);

  // 3. Unsupported high-level VP9 config tags error with WEBCODECS_UNSUPPORTED for Rust fallback
  const wUnsup = createSandbox({
    document: {
      createElement: () => {
        const el = {
          videoWidth: 2048,
          videoHeight: 2048,
          duration: 1,
          set src(_v) { setTimeout(() => el.onloadedmetadata?.(), 0); },
          removeAttribute() {},
          load() {},
        };
        return el;
      },
    },
    VideoEncoder: class {
      static async isConfigSupported() { return { supported: false }; }
    },
    WebMMuxer: { ArrayBufferTarget: class {}, Muxer: class {} },
  });
  await assert.rejects(
    () => wUnsup.stickerWebcodecsTranscode(new Uint8Array([1]).buffer, "4k.mp4", 500000, 0, "video", 2048, 2048, () => {}),
    /WEBCODECS_UNSUPPORTED/,
  );
});

test("video transcode with Infinity duration does not collapse watchdog timeout to 0ms", async () => {
  const rvfcs = [];
  let videoEl;
  const w = createSandbox({
    document: {
      createElement: () => {
        videoEl = {
          videoWidth: 100,
          videoHeight: 100,
          duration: Infinity,
          set src(_v) { setTimeout(() => videoEl.onloadedmetadata?.(), 0); },
          removeAttribute() {},
          load() {},
          play: async () => {},
          requestVideoFrameCallback: (cb) => rvfcs.push(cb),
        };
        return videoEl;
      },
    },
    createImageBitmap: async () => ({ close() {} }),
    OffscreenCanvas: class { getContext() { return { clearRect() {}, drawImage() {} }; } },
    VideoFrame: class { close() {} },
    VideoEncoder: class {
      constructor() { this.state = "configured"; }
      static async isConfigSupported() { return { supported: true }; }
      configure() {}
      encode() {}
      async flush() {}
      close() { this.state = "closed"; }
    },
    WebMMuxer: {
      ArrayBufferTarget: class { constructor() { this.buffer = new Uint8Array([1, 2, 3]).buffer; } },
      Muxer: class { constructor(o) { this.target = o.target; } addVideoChunk() {} finalize() {} },
    },
  });

  const pending = w.stickerWebcodecsTranscode(
    new Uint8Array([1]).buffer,
    "stream.mp4",
    500000,
    0,
    "video",
    512,
    512,
    () => {},
  );
  while (rvfcs.length === 0) await new Promise((r) => setTimeout(r, 2));
  await new Promise((r) => setTimeout(r, 15)); // would immediately fail if watchdog were 0ms
  rvfcs.shift()(0, { mediaTime: 0.05 });
  videoEl.onended?.();
  const out = await pending;
  assert.deepEqual(Array.from(out), [1, 2, 3]);
});

test("native probe handles 0-delay GIF frames, avoids full-frame decode for binary GIF, generates Safari APNG thumb, and resets Infinity webm", async () => {
  // 1. ImageDecoder fallback treats 0-duration frames as 0.1s (never 0s InvalidDuration)
  const wZeroDelay = createSandbox({
    ImageDecoder: class {
      constructor() {
        this.tracks = { ready: Promise.resolve(), selectedTrack: { frameCount: 3 } };
      }
      async decode() { return { image: { duration: 0, close() {} } }; }
      close() {}
    },
  });
  const resZero = await wZeroDelay.stickerNativeProbe("zero.gif", new Uint8Array([0]).buffer);
  assert.ok(Math.abs(resZero.duration - 0.3) < 1e-9, `expected 0.3s, got ${resZero.duration}`);

  // 2. Valid binary GIF skips full-frame ImageDecoder loop (decodes at most frame 0 if thumb needed)
  let decoderCalls = 0;
  const wBinGif = createSandbox({
    ImageDecoder: class {
      constructor() {
        decoderCalls += 1;
        this.tracks = { ready: Promise.resolve(), selectedTrack: { frameCount: 2 } };
      }
      async decode() { return { image: { duration: 100000, close() {} } }; }
      close() {}
    },
  });
  const gif = new Uint8Array([
    0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 1, 0, 1, 0, 0, 0, 0,
    0x21, 0xf9, 4, 0, 25, 0, 0, 0, 0x2c, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 1, 0, 0,
    0x21, 0xf9, 4, 0, 25, 0, 0, 0, 0x2c, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 1, 0, 0,
    0x3b,
  ]);
  const resBin = await wBinGif.stickerNativeProbe("fast.gif", gif.buffer);
  assert.ok(Math.abs(resBin.duration - 0.5) < 1e-9);
  assert.equal(decoderCalls, 0, "must not instantiate ImageDecoder for duration when binary parser succeeds and canvas absent");

  // 3. Safari (no ImageDecoder) APNG still produces a thumbnail
  const sig = new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
  const chunk = (type, payload) => {
    const out = new Uint8Array(12 + payload.length);
    new DataView(out.buffer).setUint32(0, payload.length, false);
    for (let i = 0; i < 4; i++) out[4 + i] = type.charCodeAt(i);
    out.set(payload, 8);
    return out;
  };
  const actl = new Uint8Array(8);
  new DataView(actl.buffer).setUint32(0, 2, false);
  const fctl = new Uint8Array(26);
  new DataView(fctl.buffer).setUint16(20, 1, false);
  new DataView(fctl.buffer).setUint16(22, 4, false);
  const apng = new Uint8Array(sig.length + 20 + 38 + 38 + 12);
  let off = 0;
  for (const part of [sig, chunk("acTL", actl), chunk("fcTL", fctl), chunk("fcTL", fctl), chunk("IEND", new Uint8Array(0))]) {
    apng.set(part, off);
    off += part.length;
  }
  const wSafariApng = createSandbox({
    createImageBitmap: async () => ({ width: 64, height: 64, close() {} }),
    document: {
      createElement: () => ({
        width: 0,
        height: 0,
        getContext: () => ({ drawImage() {} }),
        toDataURL: () => "data:image/png;base64,APNG",
      }),
    },
  });
  const resApng = await wSafariApng.stickerNativeProbe("anim.png", apng.buffer);
  assert.equal(resApng.apng, true);
  assert.ok(Math.abs(resApng.duration - 0.5) < 1e-9);
  assert.equal(resApng.thumb, "data:image/png;base64,APNG");

  // 4. Infinity webm seeks to end, seeks back to 0 for thumb, and releases video src in finally
  const seeks = [];
  let srcCleared = false;
  let loadCalled = false;
  const wWebm = createSandbox({
    document: {
      createElement: (tag) => {
        if (tag === "canvas") {
          return { width: 0, height: 0, getContext: () => ({ drawImage() {} }), toDataURL: () => "data:image/png;base64,VID" };
        }
        let time = 0;
        const el = {
          preload: "",
          duration: Infinity,
          videoWidth: 100,
          videoHeight: 100,
          readyState: 2,
          set src(_v) { setTimeout(() => el.onloadedmetadata?.(), 0); },
          get currentTime() { return time; },
          set currentTime(val) {
            seeks.push(val);
            if (val > 1e5) {
              time = 3.2;
              el.duration = 3.2;
            } else {
              time = val;
            }
            setTimeout(() => el.onseeked?.(), 0);
          },
          removeAttribute(attr) { if (attr === "src") srcCleared = true; },
          load() { loadCalled = true; },
        };
        return el;
      },
    },
  });
  const resWebm = await wWebm.stickerNativeProbe("stream.webm", new Uint8Array([1]).buffer);
  assert.equal(resWebm.duration, 3.2);
  assert.equal(resWebm.thumb, "data:image/png;base64,VID");
  assert.deepEqual(seeks, [1e10, 0]);
  assert.equal(srcCleared, true);
  assert.equal(loadCalled, true);
});
