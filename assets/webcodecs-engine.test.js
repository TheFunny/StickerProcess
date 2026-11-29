const assert = require("node:assert/strict");
const fs = require("node:fs");
const test = require("node:test");

const source = fs.readFileSync("assets/webcodecs-engine.js", "utf8");

test("native probe sums every GIF frame and closes ImageDecoder", async () => {
  let decodedFrames = 0;
  let closed = 0;
  class FakeImageDecoder {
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
  }
  global.window = global;
  global.ImageDecoder = FakeImageDecoder;

  (0, eval)(source);
  const result = await global.stickerNativeProbe(
    "long.gif",
    new Uint8Array([0]).buffer,
  );

  assert.equal(decodedFrames, 1000);
  assert.equal(closed, 1);
  assert.ok(Math.abs(result.duration - 1) < 1e-9);
});

test("native probe sums APNG frame delays, flags apng, and closes decoder", async () => {
  const delays = [1e6, 3e6, 0.5e6];
  let closed = 0;
  class FakeImageDecoder {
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
  }
  global.window = global;
  global.ImageDecoder = FakeImageDecoder;

  (0, eval)(source);
  const result = await global.stickerNativeProbe("anim.apng", new Uint8Array([0]).buffer);

  assert.equal(result.apng, true);
  assert.equal(closed, 1);
  assert.ok(Math.abs(result.duration - 4.5) < 1e-9);
});

test("native probe leaves static png duration at 0", async () => {
  let closed = 0;
  class FakeImageDecoder {
    constructor() {
      this.tracks = { ready: Promise.resolve(), selectedTrack: { frameCount: 1 } };
    }
    async decode() {
      throw new Error("static png must not decode frames");
    }
    close() { closed += 1; }
  }
  global.window = global;
  global.ImageDecoder = FakeImageDecoder;

  (0, eval)(source);
  const result = await global.stickerNativeProbe("still.png", new Uint8Array([0]).buffer);

  assert.equal(closed, 1);
  assert.deepEqual(result, { duration: 0, apng: false });
});

test("compatibility assets include the ffmpeg glue and handle slash in query/hash", async () => {
  const requested = [];
  global.window = global;
  global.location = { href: "http://localhost/StickerProcess/?foo=a/b#/x/y" };
  global.fetch = async (url, options) => {
    requested.push({ url, method: options.method });
    return new Response(null, {
      status: 200,
      headers: { "Content-Length": "1", "Content-Type": "text/javascript" },
    });
  };

  (0, eval)(source);
  const result = await global.stickerCompatAssets();

  assert.deepEqual(result.ffmpegMissing, []);
  assert.ok(requested.some(({ url }) => url === "http://localhost/StickerProcess/ffmpeg-engine.js"));
});

test("image transcode upscales small inputs, handles 0, keeps odd dimensions, and closes decoder", async () => {
  let canvasSize = null;
  let closed = 0;
  let imgDims = { w: 200, h: 100 };
  global.window = global;
  global.ImageDecoder = class {
    constructor() { this.tracks = { ready: Promise.resolve() }; }
    async decode() {
      return { image: { displayWidth: imgDims.w, displayHeight: imgDims.h, close() {} } };
    }
    close() { closed += 1; }
  };
  global.OffscreenCanvas = class {
    constructor(w, h) { canvasSize = { w, h }; }
    getContext() { return { drawImage() {} }; }
    async convertToBlob() { return { async arrayBuffer() { return new Uint8Array([1]).buffer; } }; }
  };

  (0, eval)(source);
  const bytes = new Uint8Array([1]);

  await global.stickerWebcodecsTranscode(bytes, "small.png", 0, 0, "image", 512, 512, () => {});
  assert.deepEqual(canvasSize, { w: 512, h: 256 }, "small image must upscale to fit 512x512");

  await global.stickerWebcodecsTranscode(bytes, "w.png", 0, 0, "image", 512, 0, () => {});
  assert.deepEqual(canvasSize, { w: 512, h: 256 }, "width-only scaling");

  await global.stickerWebcodecsTranscode(bytes, "h.png", 0, 0, "image", 0, 512, () => {});
  assert.deepEqual(canvasSize, { w: 1024, h: 512 }, "height-only scaling");

  imgDims = { w: 101, h: 73 };
  await global.stickerWebcodecsTranscode(bytes, "odd.png", 0, 0, "image", 0, 0, () => {});
  assert.deepEqual(canvasSize, { w: 101, h: 73 }, "0x0 image keeps exact odd dimensions");
  assert.equal(closed, 4);
});

test("video transcode enforces fps, reuses OffscreenCanvas, and waits for in-flight final frame on onended", async () => {
  let canvasesCreated = 0;
  let encodedTimestamps = [];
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

  global.window = global;
  global.URL.createObjectURL = () => "blob:fake-mp4";
  global.URL.revokeObjectURL = () => {};
  global.document = { createElement: () => new FakeVideoElement() };
  global.OffscreenCanvas = class {
    constructor() { canvasesCreated += 1; }
    getContext() { return { clearRect() {}, drawImage() {} }; }
  };
  global.createImageBitmap = async () => {
    await new Promise((r) => setTimeout(r, 15));
    return { close() {} };
  };
  global.VideoFrame = class {
    constructor(_src, opts) { this.timestamp = opts.timestamp; }
    close() {}
  };
  global.VideoEncoder = class {
    static async isConfigSupported() { return { supported: true }; }
    constructor(init) { this.output = init.output; this.encodeQueueSize = 0; }
    configure() {}
    encode(vf) {
      assert.equal(flushed, false, "must not flush before in-flight final frame encodes");
      encodedTimestamps.push(vf.timestamp);
    }
    async flush() { flushed = true; }
    close() { this.state = "closed"; }
  };
  global.WebMMuxer = {
    ArrayBufferTarget: class { constructor() { this.buffer = new Uint8Array([9, 9]).buffer; } },
    Muxer: class {
      constructor(opts) { this.target = opts.target; }
      addVideoChunk() {}
      finalize() {}
    },
  };

  (0, eval)(source);
  const promise = global.stickerWebcodecsTranscode(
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

test("native probe resolves Chrome Infinity duration webm via seek fallback", async () => {
  global.window = global;
  global.URL.createObjectURL = () => "blob:inf-webm";
  global.URL.revokeObjectURL = () => {};
  global.document = {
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
  };

  (0, eval)(source);
  const res = await global.stickerNativeProbe("stream.webm", new Uint8Array([1]).buffer);
  assert.deepEqual(res, { duration: 2.75, apng: false });
});
