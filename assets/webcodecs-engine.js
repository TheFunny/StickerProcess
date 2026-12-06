// StickerProcess web engine glue (Route B: WebCodecs + webm-muxer).
// Loaded by src/transcoder/web.rs via injected <script>; all functions on window.
// Contract: stickerWebcodecsProbeSupport / stickerWebcodecsTranscode /
//           stickerWebcodecsCancel / stickerNativeProbe / stickerDownload /
//           stickerCompatAssets（兼容性报告用，只发 HEAD）
// 管线移植自 wasm-demo/webcodecs-demo：解码（<video>+rVFC / ImageDecoder）→
// OffscreenCanvas 等比缩放 → VideoEncoder(vp9 8-bit) → webm-muxer。
// 码率/factor 全由 Rust 侧算好传入（与桌面 command.rs 一致，JS 不重复实现）。
(() => {
  let cancelRequested = false;
  // 当前视频播放的失败函数：cancel 直接以 cancelled 结算，不等 watchdog（最长 ~几分钟）
  let abortPlayback = null;

  const MIME_BY_EXT = {
    jpg: "image/jpeg", jpeg: "image/jpeg", png: "image/png",
    webp: "image/webp", gif: "image/gif",
  };
  const extOf = (name) => {
    const m = /\.([a-z0-9]+)$/i.exec(name);
    return m ? m[1].toLowerCase() : "";
  };
  // 与桌面 ffmpeg `scale=W:H:force_original_aspect_ratio=decrease` 对齐：
  // 允许小图等比放大至贴合目标框，单边 0 按另一边等比，双 0 保持原尺寸。
  function fitDims(w, h, maxW, maxH, requireEven) {
    let s = 1;
    if (maxW > 0 && maxH > 0) s = Math.min(maxW / w, maxH / h);
    else if (maxW > 0) s = maxW / w;
    else if (maxH > 0) s = maxH / h;
    let width = Math.max(1, Math.round(w * s));
    let height = Math.max(1, Math.round(h * s));
    if (maxW > 0) width = Math.min(width, maxW);
    if (maxH > 0) height = Math.min(height, maxH);
    if (requireEven) {
      // WebCodecs VP9 (YUV420) 要求偶数宽高；先 round 再取偶避免 49*(512/49)=511.9999 → 510
      width = Math.max(2, Math.floor(width / 2) * 2);
      height = Math.max(2, Math.floor(height / 2) * 2);
    }
    return { width, height };
  }
  // 按输出像素数选择 VP9 Level：≤512×512 保持原 vp09.00.10.08，大分辨率升档避免严格编码器拒收
  function vp9CodecFor(w, h) {
    const px = w * h;
    const level =
      px <= 512 * 512 ? "10" :
      px <= 2228224 ? "40" :
      px <= 8912896 ? "50" : "60";
    return `vp09.00.${level}.08`;
  }
  // 超时兜底：无 H.264 解码器的浏览器里 <video> 不报错而是永久挂起
  // （networkState=2 无事件）；缺它任务会永远卡 Probing。
  const withTimeout = (promise, ms, msg) => {
    let timer;
    return Promise.race([
      promise,
      new Promise((_, rej) => {
        timer = setTimeout(() => rej(new Error(msg)), ms);
      }),
    ]).finally(() => clearTimeout(timer));
  };

  // 逐帧解码累加时长（μs→s）；image.duration 缺失按 100ms（GIF/APNG 同款）。
  const sumFrameDurations = async (d) => {
    const n = d.tracks.selectedTrack.frameCount;
    let total = 0;
    for (let i = 0; i < n; i++) {
      const { image } = await d.decode({ frameIndex: i });
      total += (image.duration ?? 100000) / 1e6;
      image.close();
    }
    return total;
  };

  // ---- 统一原生探测（GIF/APNG/MP4/图片）：不加载任何引擎、不依赖 VideoEncoder ----
  // 返回 { duration: 秒, apng: bool }。0/false 表示未知/否。
  // GIF 用 ImageDecoder 累加帧时长；PNG 靠 frameCount>1 判 APNG；MP4/WebM 走 <video> 元数据。
  window.stickerNativeProbe = async (name, data) => {
    try {
      const ext = extOf(name);
      if (ext === "gif") {
        const d = new ImageDecoder({ data, type: "image/gif" });
        try {
          await d.tracks.ready;
          return { duration: await sumFrameDurations(d), apng: false };
        } finally {
          d.close?.();
        }
      }
      if (ext === "png" || ext === "apng") {
        const d = new ImageDecoder({ data, type: "image/png" });
        try {
          await d.tracks.ready;
          // 静态 png 无时长；APNG（frameCount>1）逐帧累加 fcTL 延迟
          if (d.tracks.selectedTrack.frameCount <= 1) return { duration: 0, apng: false };
          return { duration: await sumFrameDurations(d), apng: true };
        } finally {
          d.close?.();
        }
      }
      if (ext === "mp4" || ext === "webm") {
        const url = URL.createObjectURL(new Blob([data], { type: ext === "webm" ? "video/webm" : "video/mp4" }));
        try {
          const v = document.createElement("video");
          v.preload = "metadata";
          v.src = url;
          await withTimeout(
            new Promise((res, rej) => {
              v.onloadedmetadata = res;
              v.onerror = () => rej(new Error("metadata failed"));
            }),
            10000,
            "mp4 metadata timeout"
          );
          if (v.duration === Infinity) {
            v.currentTime = 1e10;
            await withTimeout(
              new Promise((res) => {
                const done = () => res();
                v.onseeked = done;
                v.ontimeupdate = done;
              }),
              2000,
              "seek duration timeout"
            ).catch(() => {});
          }
          const dur = isFinite(v.duration) && v.duration > 0
            ? v.duration
            : (isFinite(v.currentTime) && v.currentTime > 0 ? v.currentTime : 0);
          return { duration: dur, apng: false };
        } finally {
          URL.revokeObjectURL(url);
        }
      }
      return { duration: 0, apng: false };
    } catch {
      return { duration: 0, apng: false };
    }
  };

  // ---- capability probe：B 引擎 MP4 路径是否可用 ----
  // rVFC 是抓帧循环的硬依赖（MP4 路径必用）。Firefox 版本窗口：WebCodecs=130+、
  // rVFC=132+、ImageDecoder=133+——Firefox 130/131 有 VP9 isConfigSupported=true
  // 却无 rVFC，caps 必须拦（否则 MP4 误路由本引擎、Run 必炸）；Firefox 133+
  // 三件齐 → caps 真、MP4 走 B 快路径属预期。图片路径（kind=image）不查 caps。
  // 返回明细对象而不是单个 bool：路由只用 vp9 那一项（Rust 侧 webcodecs_supported
  // 由明细算），兼容性报告要逐项展示——只回 bool 时用户看不到到底缺哪一项。
  window.stickerWebcodecsProbeSupport = async () => {
    const d = {
      videoEncoder: typeof VideoEncoder !== "undefined",
      muxer: typeof WebMMuxer !== "undefined",
      rvfc:
        typeof HTMLVideoElement !== "undefined" &&
        "requestVideoFrameCallback" in HTMLVideoElement.prototype,
      imageDecoder: typeof ImageDecoder !== "undefined",
      offscreenCanvas:
        typeof OffscreenCanvas !== "undefined" &&
        typeof OffscreenCanvas.prototype.convertToBlob === "function",
      vp9_8bit: false,
    };
    if (d.videoEncoder) {
      const r = await VideoEncoder.isConfigSupported({
        codec: "vp09.00.10.08", width: 512, height: 512, bitrate: 500000,
      }).catch(() => null);
      d.vp9_8bit = !!(r && r.supported);
    }
    return d;
  };

  // ---- 兼容性报告：引擎资产可达性（只发 HEAD，绝不加载 29.5MB 的 core）----
  // 缺失路径在静态服务器/Pages 上常被兜底成 HTML 200（本仓库部署就用 404.html
  // 兜 SPA），只看 res.ok 会把缺件报成可用——必须同时看 content-type 与长度。
  window.stickerCompatAssets = async () => {
    const reachable = async (file) => {
      try {
        const res = await fetch(new URL(file, location.href).href, { method: "HEAD" });
        if (!res.ok) return false;
        const type = res.headers.get("Content-Type") || "";
        const len = Number(res.headers.get("Content-Length")) || 0;
        return !type.includes("text/html") && len > 0;
      } catch {
        return false;
      }
    };
    const missing = async (files) => {
      const ok = await Promise.all(files.map(reachable));
      return files.filter((_, i) => !ok[i]);
    };
    return {
      webcodecsMissing: await missing(["webm-muxer.js", "webcodecs-engine.js"]),
      ffmpegMissing: await missing([
        "ffmpeg.js",
        "ffmpeg-engine.js",
        "814.ffmpeg.js",
        "ffmpeg-core-st.js",
        "ffmpeg-core-st.wasm",
      ]),
    };
  };

  // ---- 图片 → PNG：解码首帧 → canvas 缩放 → PNG 字节（无损）----
  async function transcodeImage(data, name, maxW, maxH, onProgress) {
    const mime = MIME_BY_EXT[extOf(name)] || "image/png";
    const decoder = new ImageDecoder({ data, type: mime });
    let dims;
    try {
      await decoder.tracks.ready;
      const { image } = await decoder.decode({ frameIndex: 0 });
      try {
        dims = fitDims(image.displayWidth, image.displayHeight, maxW, maxH, false);
        const c = new OffscreenCanvas(dims.width, dims.height);
        const ctx = c.getContext("2d");
        ctx.imageSmoothingEnabled = true;
        ctx.imageSmoothingQuality = "high";
        ctx.drawImage(image, 0, 0, dims.width, dims.height);
        onProgress(0.9);
        const blob = await c.convertToBlob({ type: "image/png" });
        const out = new Uint8Array(await blob.arrayBuffer());
        onProgress(1);
        return out;
      } finally {
        image.close();
      }
    } finally {
      decoder.close?.();
    }
  }

  // ---- rVFC 播放抓帧循环：唯一媒体时间采样 + 帧率节流 + 编码队列背压 ----
  async function pumpVideoFrames({
    v,
    encoder,
    getEncodeError,
    canvas,
    ctx,
    dims,
    fps,
    frameRate,
    onProgress,
  }) {
    let frameNo = 0;
    let lastUs = -1;
    let nextDueUs = 0;
    const stepUs = fps > 0 ? 1e6 / fps : 0;
    const durUs = Math.round((v.duration || 0) * 1e6);
    const gop = Math.max(1, Math.round(frameRate * 2));
    // 整体超时（≥10× 实时）：中途解码 stall 不让任务永远卡 Processing。
    const playMs = 30000 + Math.ceil(v.duration || 10) * 20000;

    await withTimeout(
      new Promise((res, rej) => {
        let settled = false;
        let ended = false;
        let inFlight = null;
        const fail = (e) => { if (!settled) { settled = true; rej(e); } };
        const maybeResolve = () => {
          if (!settled && ended && !inFlight) {
            settled = true;
            res();
          }
        };
        abortPlayback = fail;

        const waitForEncoderQueue = async () => {
          if ((encoder.encodeQueueSize ?? 0) <= 8) return;
          v.pause?.();
          while (
            !settled &&
            !cancelRequested &&
            !getEncodeError() &&
            (encoder.encodeQueueSize ?? 0) > 4
          ) {
            await new Promise((r) => setTimeout(r, 10));
          }
          if (!settled && !cancelRequested && !getEncodeError() && !ended) {
            await v.play?.().catch(() => {});
          }
        };

        const grab = (_now, meta) => {
          if (settled || ended) return;
          inFlight = (async () => {
            if (cancelRequested) return fail(new Error("cancelled"));
            const err = getEncodeError();
            if (err) return fail(err);
            const tsUs = Math.round(meta.mediaTime * 1e6);
            if (tsUs > lastUs && (fps <= 0 || tsUs >= nextDueUs)) {
              lastUs = tsUs;
              if (fps > 0) {
                nextDueUs = Math.max(nextDueUs + stepUs, tsUs + 1);
              }
              await waitForEncoderQueue();
              if (settled || cancelRequested || getEncodeError()) return;
              const bmp = await createImageBitmap(v);
              try {
                ctx.clearRect(0, 0, dims.width, dims.height);
                ctx.drawImage(bmp, 0, 0, dims.width, dims.height);
              } finally {
                bmp.close();
              }
              const vf = new VideoFrame(canvas, {
                timestamp: tsUs,
                duration: Math.round(1e6 / frameRate),
              });
              encoder.encode(vf, { keyFrame: frameNo % gop === 0 });
              vf.close();
              frameNo++;
              if (durUs > 0) onProgress(Math.min(tsUs / durUs, 0.99));
            } else if (tsUs > lastUs) {
              lastUs = tsUs;
            }
          })()
            .catch(fail)
            .finally(() => {
              inFlight = null;
              if (ended) {
                maybeResolve();
              } else if (!settled) {
                v.requestVideoFrameCallback(grab);
              }
            });
        };

        v.onended = () => {
          ended = true;
          maybeResolve();
        };
        v.onerror = () => fail(new Error("video playback failed"));
        v.requestVideoFrameCallback(grab);
        v.play().catch(fail);
      }),
      playMs,
      "mp4 playback stalled (watchdog)"
    );
  }

  // ---- 视频（仅 MP4）→ VP9 webm（无 alpha；GIF/APNG 归 A 引擎）----
  async function transcodeVideo(data, name, bitrate, fps, maxW, maxH, onProgress) {
    if (typeof WebMMuxer === "undefined") throw new Error("webm-muxer.js not loaded");
    if (cancelRequested) throw new Error("cancelled");
    const url = URL.createObjectURL(new Blob([data], { type: "video/mp4" }));
    const v = document.createElement("video");
    v.src = url;
    v.muted = true;
    v.playsInline = true;
    // 外层 finally 兜底：异常/取消路径也要 close encoder（否则反复取消会累积编码器）
    let encoder = null;
    try {
      await withTimeout(
        new Promise((res, rej) => {
          v.onloadedmetadata = res;
          v.onerror = () => rej(new Error("mp4 open failed"));
        }),
        10000,
        "mp4 metadata timeout"
      );
      const dims = fitDims(v.videoWidth, v.videoHeight, maxW, maxH, true);
      const frameRate = fps > 0 ? fps : 30;
      const encConfig = {
        codec: vp9CodecFor(dims.width, dims.height),
        width: dims.width,
        height: dims.height,
        bitrate,
        framerate: frameRate,
        latencyMode: "quality",
        // ponytail: alpha:'keep' 真机不支持；MP4 无透明需求，GIF/APNG 走 A 引擎
      };
      if (typeof VideoEncoder.isConfigSupported === "function") {
        const sup = await VideoEncoder.isConfigSupported(encConfig).catch(() => null);
        if (sup && !sup.supported) {
          throw new Error(`VP9 ${encConfig.codec} (${dims.width}x${dims.height}) not supported by browser`);
        }
      }

      const muxer = new WebMMuxer.Muxer({
        target: new WebMMuxer.ArrayBufferTarget(),
        video: { codec: "V_VP9", width: dims.width, height: dims.height, frameRate },
        firstTimestampBehavior: "offset",
      });
      let encodeError = null;
      encoder = new VideoEncoder({
        output: (chunk, meta) => muxer.addVideoChunk(chunk, meta),
        error: (e) => { encodeError = e; },
      });
      encoder.configure(encConfig);

      const canvas = new OffscreenCanvas(dims.width, dims.height);
      const ctx = canvas.getContext("2d");
      ctx.imageSmoothingEnabled = true;
      ctx.imageSmoothingQuality = "high";

      await pumpVideoFrames({
        v,
        encoder,
        getEncodeError: () => encodeError,
        canvas,
        ctx,
        dims,
        fps,
        frameRate,
        onProgress,
      });

      await encoder.flush();
      if (encodeError) throw encodeError;
      encoder.close();
      muxer.finalize();
      onProgress(1);
      return new Uint8Array(muxer.target.buffer);
    } finally {
      if (encoder && encoder.state !== "closed") encoder.close();
      abortPlayback = null;
      URL.revokeObjectURL(url);
      v.removeAttribute("src");
      v.load();
    }
  }

  // kind: "video" | "image"（Rust 按媒体类型决定；video 仅 MP4）
  window.stickerWebcodecsTranscode = async (data, name, bitrate, fps, kind, width, height, onProgress) => {
    cancelRequested = false;
    // wasm 内存 buffer 不可 transfer——ImageDecoder/Blob 会拷贝，仍统一 slice 兜底
    const buf = new Uint8Array(data).slice();
    if (kind === "image") return transcodeImage(buf, name, width, height, onProgress);
    return transcodeVideo(buf, name, bitrate, fps, width, height, onProgress);
  };

  window.stickerWebcodecsCancel = () => {
    cancelRequested = true;
    if (abortPlayback) abortPlayback(new Error("cancelled"));
  };

  // 通用下载（task_list 输出大小点击）。放本文件而非 ffmpeg-engine.js：
  // 每个任务探测必经本 glue（native_probe 注入），ffmpeg glue 只有 GIF/APNG
  // 才加载；且本文件顶层无条件执行（ffmpeg glue 是 async IIFE，core 失败即断）
  window.stickerDownload = (data, filename) => {
    const url = URL.createObjectURL(new Blob([data]));
    const a = document.createElement("a");
    a.href = url;
    a.download = filename;
    a.click();
    setTimeout(() => URL.revokeObjectURL(url), 5000);
  };
})();
