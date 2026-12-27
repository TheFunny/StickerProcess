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

  // 与 src/media.rs::mime_for_ext 对齐的扩展名→MIME 表。
  const MIME_BY_EXT = {
    jpg: "image/jpeg",
    jpeg: "image/jpeg",
    png: "image/png",
    apng: "image/png",
    webp: "image/webp",
    gif: "image/gif",
    mp4: "video/mp4",
    webm: "video/webm",
  };
  const extOf = (name) => {
    const m = /\.([a-z0-9]+)$/i.exec(name);
    return m ? m[1].toLowerCase() : "";
  };
  // 与桌面 ffmpeg `scale=W:H:force_original_aspect_ratio=decrease` 对齐：
  // 允许小图等比放大至贴合目标框，单边 0 按另一边等比，双 0 保持原尺寸。
  function fitDims(w, h, maxW, maxH, requireEven) {
    if (!Number.isFinite(w) || !Number.isFinite(h) || w <= 0 || h <= 0) {
      throw new Error(`invalid media dimensions (${w}x${h})`);
    }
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

  // ---- 纯 JS 二进制头解析兜底（无 ImageDecoder 的 Safari / 旧浏览器）----
  const toBytes = (data) => (data instanceof Uint8Array ? data : new Uint8Array(data));

  // 解析 GIF 块序列，仅累加 Graphic Control Extension (0x21 0xF9) 的帧延时。
  // 正确跳过色表、LZW 图像子块与扩展子块，避免图像载荷里的 21 F9 误触发。
  function probeGifDurationBytes(raw) {
    const b = toBytes(raw);
    if (b.length < 13) return 0;
    const sig = String.fromCharCode(b[0], b[1], b[2], b[3], b[4], b[5]);
    if (sig !== "GIF87a" && sig !== "GIF89a") return 0;
    let pos = 13;
    const packed = b[10];
    if (packed & 0x80) {
      pos += 3 * (1 << ((packed & 0x07) + 1));
    }
    const skipSubBlocks = () => {
      while (pos < b.length) {
        const len = b[pos++];
        if (len === 0) break;
        pos += len;
      }
    };
    let total = 0;
    let frames = 0;
    let pendingDelayCs = null;
    while (pos < b.length) {
      const intro = b[pos++];
      if (intro === 0x3b) break; // Trailer
      if (intro === 0x21) {
        if (pos >= b.length) break;
        const label = b[pos++];
        if (label === 0xf9 && pos + 5 <= b.length && b[pos] === 4) {
          pendingDelayCs = b[pos + 2] | (b[pos + 3] << 8);
          pos += 5;
          if (pos < b.length && b[pos] === 0) pos++;
        } else {
          skipSubBlocks();
        }
      } else if (intro === 0x2c) {
        if (pos + 9 > b.length) break;
        const lct = b[pos + 8];
        pos += 9;
        if (lct & 0x80) {
          pos += 3 * (1 << ((lct & 0x07) + 1));
        }
        if (pos >= b.length) break;
        pos++; // LZW minimum code size
        skipSubBlocks();
        frames++;
        const cs = pendingDelayCs ?? 0;
        total += cs > 0 ? cs / 100 : 0.1;
        pendingDelayCs = null;
      } else {
        break;
      }
    }
    return frames > 0 ? total : 0;
  }

  // 解析 PNG chunk：检查 acTL（num_frames > 1 判定 APNG）并累加 fcTL 帧延时。
  function probePngApngBytes(raw) {
    const b = toBytes(raw);
    if (
      b.length < 8 ||
      b[0] !== 0x89 || b[1] !== 0x50 || b[2] !== 0x4e || b[3] !== 0x47 ||
      b[4] !== 0x0d || b[5] !== 0x0a || b[6] !== 0x1a || b[7] !== 0x0a
    ) {
      return { duration: 0, apng: false };
    }
    const view = new DataView(b.buffer, b.byteOffset, b.byteLength);
    let pos = 8;
    let numFrames = 0;
    let duration = 0;
    while (pos + 12 <= b.length) {
      const len = view.getUint32(pos, false);
      const type = String.fromCharCode(b[pos + 4], b[pos + 5], b[pos + 6], b[pos + 7]);
      const dataStart = pos + 8;
      if (dataStart + len + 4 > b.length) break;
      if (type === "acTL" && len >= 8) {
        numFrames = view.getUint32(dataStart, false);
      } else if (type === "fcTL" && len >= 26) {
        const delayNum = view.getUint16(dataStart + 20, false);
        const delayDen = view.getUint16(dataStart + 22, false) || 100;
        duration += delayNum > 0 ? delayNum / delayDen : 0.1;
      } else if (type === "IEND") {
        break;
      }
      pos = dataStart + len + 4;
    }
    if (numFrames <= 1) return { duration: 0, apng: false };
    return { duration, apng: true };
  }

  function drawScaled(ctx, source, width, height) {
    ctx.imageSmoothingEnabled = true;
    ctx.imageSmoothingQuality = "high";
    ctx.drawImage(source, 0, 0, width, height);
  }

  // 生成 64×64 轻量 PNG 缩略图 data URL（用于任务行预览，失败静默返回 "" 不影响探测）。
  function makeThumbDataUrl(source, sw, sh) {
    if (!source || !sw || !sh || typeof document === "undefined" || typeof document.createElement !== "function") {
      return "";
    }
    try {
      const dims = fitDims(sw, sh, 64, 64, false);
      const c = document.createElement("canvas");
      if (!c || typeof c.getContext !== "function" || typeof c.toDataURL !== "function") {
        return "";
      }
      c.width = dims.width;
      c.height = dims.height;
      const ctx = c.getContext("2d");
      if (!ctx || typeof ctx.drawImage !== "function") return "";
      drawScaled(ctx, source, dims.width, dims.height);
      return c.toDataURL("image/png");
    } catch {
      return "";
    }
  }

  // 用 ImageDecoder 累加多帧动图时长并截取首帧缩略图（GIF 与 APNG 共用）。
  async function decodeAnimatedImageProbe(data, mime, requireMultiFrame) {
    const d = new ImageDecoder({ data, type: mime });
    try {
      await d.tracks.ready;
      const n = d.tracks.selectedTrack.frameCount;
      if (requireMultiFrame && n <= 1) {
        return { duration: 0, animated: false, thumb: "" };
      }
      let duration = 0;
      let thumb = "";
      for (let i = 0; i < n; i++) {
        const { image } = await d.decode({ frameIndex: i });
        if (i === 0) {
          thumb = makeThumbDataUrl(image, image.displayWidth, image.displayHeight);
        }
        const frameUs = typeof image.duration === "number" && image.duration > 0 ? image.duration : 100000;
        duration += frameUs / 1e6;
        image.close();
      }
      return { duration, animated: n > 1, thumb };
    } finally {
      d.close?.();
    }
  }

  async function tryImageThumb(data, mime) {
    if (typeof document === "undefined" || typeof document.createElement !== "function") {
      return "";
    }
    try {
      const decoded = await decodeFirstImageFrame(data, mime);
      try {
        return makeThumbDataUrl(decoded.source, decoded.width, decoded.height);
      } finally {
        decoded.release();
      }
    } catch {
      return "";
    }
  }

  // ---- 统一原生探测（GIF/APNG/MP4/图片）：不加载任何引擎、不依赖 VideoEncoder ----
  // 返回 { duration: 秒, apng: bool, thumb?: dataURL }。0/false 表示未知/否。
  // 优先用 ImageDecoder；Safari 等缺 ImageDecoder 的浏览器自动退回纯 JS 块解析。
  window.stickerNativeProbe = async (name, data) => {
    // wasm 传入的 data 背靠线性内存，必须在首个 await 之前同步拷贝，防止并发
    // memory.grow() 令后续 tryImageThumb / Blob 读到已 detach 的视图。
    const buf = new Uint8Array(data).slice();
    try {
      const ext = extOf(name);
      if (ext === "gif") {
        // 优先走 O(chunk) 纯 JS 二进制头解析，避免长 GIF 在主线程全帧像素解码卡顿；
        // 仅头解析无结果时回退 ImageDecoder（补全 0 延迟帧兜底）。
        let duration = probeGifDurationBytes(buf);
        let thumb = "";
        if (duration > 0) {
          thumb = await tryImageThumb(buf, MIME_BY_EXT.gif);
        } else if (typeof ImageDecoder !== "undefined") {
          const decoded = await decodeAnimatedImageProbe(buf, MIME_BY_EXT.gif, false);
          duration = decoded.duration;
          thumb = decoded.thumb;
        } else {
          thumb = await tryImageThumb(buf, MIME_BY_EXT.gif);
        }
        return thumb ? { duration, apng: false, thumb } : { duration, apng: false };
      }
      if (ext === "png" || ext === "apng") {
        // 先用 O(chunk) 解析 acTL/fcTL，命中 APNG 时免去全帧像素解码；
        // 未解析出 PNG 头（如测试桩或异常流）再回退 ImageDecoder。
        const parsed = probePngApngBytes(buf);
        let duration = parsed.duration;
        let apng = parsed.apng;
        let thumb = "";
        if (!apng && typeof ImageDecoder !== "undefined") {
          // 静态 png 无时长；APNG（frameCount>1）逐帧累加 fcTL 延迟
          const decoded = await decodeAnimatedImageProbe(buf, MIME_BY_EXT.png, true);
          duration = decoded.duration;
          apng = decoded.animated;
          thumb = decoded.thumb;
        }
        if (!thumb) {
          thumb = await tryImageThumb(buf, MIME_BY_EXT.png);
        }
        return thumb ? { duration, apng, thumb } : { duration, apng };
      }
      if (ext === "jpg" || ext === "jpeg" || ext === "webp") {
        const thumb = await tryImageThumb(buf, MIME_BY_EXT[ext] || "image/png");
        return thumb ? { duration: 0, apng: false, thumb } : { duration: 0, apng: false };
      }
      if (ext === "mp4" || ext === "webm") {
        const url = URL.createObjectURL(new Blob([buf], { type: MIME_BY_EXT[ext] }));
        const v = document.createElement("video");
        try {
          v.preload = "auto";
          v.muted = true;
          v.playsInline = true;
          v.src = url;
          await withTimeout(
            new Promise((res, rej) => {
              v.onloadedmetadata = res;
              v.onerror = () => rej(new Error("metadata failed"));
            }),
            10000,
            "mp4 metadata timeout"
          );
          let seekedToEnd = false;
          if (v.duration === Infinity) {
            seekedToEnd = true;
            await withTimeout(
              new Promise((res) => {
                v.onseeked = () => res();
                v.currentTime = 1e10;
              }),
              2000,
              "seek duration timeout"
            ).catch(() => {});
          }
          const dur = isFinite(v.duration) && v.duration > 0
            ? v.duration
            : (isFinite(v.currentTime) && v.currentTime > 0 ? v.currentTime : 0);
          let thumb = "";
          if (v.videoWidth > 0 && v.videoHeight > 0) {
            if (seekedToEnd) {
              // 探完末帧时长后回跳第 0 秒再截缩略图，避免缩略图停在淡出黑帧。
              await withTimeout(
                new Promise((res) => {
                  v.onseeked = () => res();
                  v.currentTime = 0;
                }),
                500,
                "seek thumb reset timeout"
              ).catch(() => {});
            }
            if ((v.readyState ?? 0) < 2 && typeof v.addEventListener === "function") {
              await withTimeout(
                new Promise((res) => {
                  v.addEventListener("loadeddata", res, { once: true });
                }),
                1500,
                "thumb timeout"
              ).catch(() => {});
            }
            if ((v.readyState ?? 0) >= 2) {
              thumb = makeThumbDataUrl(v, v.videoWidth, v.videoHeight);
            }
          }
          return thumb ? { duration: dur, apng: false, thumb } : { duration: dur, apng: false };
        } finally {
          v.onloadedmetadata = null;
          v.onseeked = null;
          v.onerror = null;
          v.removeAttribute?.("src");
          v.load?.();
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
        codec: "vp09.00.10.08", width: 512, height: 512, bitrate: 500000, framerate: 30,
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

  // ---- 图片 → PNG：解码首帧（ImageDecoder → createImageBitmap → <img>）→ canvas 缩放 → PNG ----
  async function decodeFirstImageFrame(data, mime) {
    if (typeof ImageDecoder !== "undefined") {
      const decoder = new ImageDecoder({ data, type: mime });
      try {
        await decoder.tracks.ready;
        const { image } = await decoder.decode({ frameIndex: 0 });
        return {
          source: image,
          width: image.displayWidth,
          height: image.displayHeight,
          release() {
            image.close();
            decoder.close?.();
          },
        };
      } catch (err) {
        decoder.close?.();
        throw err;
      }
    }
    const blob = new Blob([data], { type: mime });
    if (typeof createImageBitmap === "function") {
      const bmp = await createImageBitmap(blob);
      return {
        source: bmp,
        width: bmp.width,
        height: bmp.height,
        release() { bmp.close?.(); },
      };
    }
    if (typeof document !== "undefined") {
      const url = URL.createObjectURL(blob);
      try {
        const img = document.createElement("img");
        img.src = url;
        if (typeof img.decode === "function") {
          await img.decode();
        } else {
          await new Promise((res, rej) => {
            img.onload = res;
            img.onerror = () => rej(new Error("image decode failed"));
          });
        }
        return {
          source: img,
          width: img.naturalWidth || img.width,
          height: img.naturalHeight || img.height,
          release() { URL.revokeObjectURL(url); },
        };
      } catch (err) {
        URL.revokeObjectURL(url);
        throw err;
      }
    }
    throw new Error("no image decoder available in this browser");
  }

  async function renderCanvasToPng(source, width, height, onProgress) {
    if (
      typeof OffscreenCanvas !== "undefined" &&
      typeof OffscreenCanvas.prototype.convertToBlob === "function"
    ) {
      const c = new OffscreenCanvas(width, height);
      drawScaled(c.getContext("2d"), source, width, height);
      onProgress(0.9);
      const blob = await c.convertToBlob({ type: "image/png" });
      return new Uint8Array(await blob.arrayBuffer());
    }
    if (typeof document !== "undefined") {
      const c = document.createElement("canvas");
      c.width = width;
      c.height = height;
      drawScaled(c.getContext("2d"), source, width, height);
      onProgress(0.9);
      const blob = await new Promise((res, rej) => {
        c.toBlob((b) => (b ? res(b) : rej(new Error("canvas toBlob failed"))), "image/png");
      });
      return new Uint8Array(await blob.arrayBuffer());
    }
    throw new Error("no canvas PNG encoder available in this browser");
  }

  async function transcodeImage(data, name, maxW, maxH, onProgress) {
    const mime = MIME_BY_EXT[extOf(name)] || "image/png";
    const decoded = await decodeFirstImageFrame(data, mime);
    try {
      const dims = fitDims(decoded.width, decoded.height, maxW, maxH, false);
      const out = await renderCanvasToPng(decoded.source, dims.width, dims.height, onProgress);
      onProgress(1);
      return out;
    } finally {
      decoded.release();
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
    let prevEncodedUs = -1;
    let nextDueUs = 0;
    const stepUs = fps > 0 ? 1e6 / fps : 0;
    const defaultDurUs = Math.round(1e6 / frameRate);
    const durUs = Number.isFinite(v.duration) && v.duration > 0 ? Math.round(v.duration * 1e6) : 0;
    const gop = Math.max(1, Math.round(frameRate * 2));
    // 整体超时（≥10× 实时）：对 Infinity/超长值设上界（≤1h），防止 setTimeout(fn, Infinity)
    // 按 JS ToInt32 折算为 0ms 立即误杀看门狗。
    const safeDurSec = Number.isFinite(v.duration) && v.duration > 0 ? v.duration : 10;
    const playMs = Math.min(30000 + Math.ceil(safeDurSec) * 20000, 3_600_000);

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
            // 绝不吞掉 play() 拒绝：后台标签或自动播放策略拦住后吞错会让 <video> 永久暂停直到 watchdog 超时。
            await v.play?.();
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
              if (settled || cancelRequested || getEncodeError() || encoder.state === "closed") return;
              // 先于背压暂停/恢复抓当前帧，确保画面与 meta.mediaTime 对应而不受恢复播放漂移影响。
              const bmp = await createImageBitmap(v);
              try {
                if (settled || cancelRequested || getEncodeError() || encoder.state === "closed") return;
                ctx.clearRect(0, 0, dims.width, dims.height);
                ctx.drawImage(bmp, 0, 0, dims.width, dims.height);
              } finally {
                bmp.close();
              }
              await waitForEncoderQueue();
              if (settled || cancelRequested || getEncodeError() || encoder.state === "closed") return;
              const frameDurUs =
                fps > 0 || prevEncodedUs < 0
                  ? defaultDurUs
                  : Math.min(Math.max(1, tsUs - prevEncodedUs), 1_000_000);
              prevEncodedUs = tsUs;
              const vf = new VideoFrame(canvas, {
                timestamp: tsUs,
                duration: frameDurUs,
              });
              try {
                encoder.encode(vf, { keyFrame: frameNo % gop === 0 });
              } finally {
                vf.close();
              }
              frameNo++;
              if (durUs > 0 && !settled && !cancelRequested) {
                onProgress(Math.min(tsUs / durUs, 0.99));
              }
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
      if (!v.videoWidth || !v.videoHeight) {
        throw new Error("video has no video track (0x0)");
      }
      const dims = fitDims(v.videoWidth, v.videoHeight, maxW, maxH, true);
      const frameRate = fps > 0 ? fps : 30;
      let encConfig = {
        codec: vp9CodecFor(dims.width, dims.height),
        width: dims.width,
        height: dims.height,
        bitrate,
        framerate: frameRate,
        latencyMode: "quality",
        // ponytail: alpha:'keep' 真机不支持；MP4 无透明需求，GIF/APNG 走 A 引擎
      };
      if (typeof VideoEncoder.isConfigSupported === "function") {
        let sup = await VideoEncoder.isConfigSupported(encConfig).catch(() => null);
        if (sup && !sup.supported) {
          // 部分浏览器拒收 latencyMode:"quality" 但支持默认模式，回退重检一次
          const fallbackConfig = {
            codec: encConfig.codec,
            width: encConfig.width,
            height: encConfig.height,
            bitrate: encConfig.bitrate,
            framerate: encConfig.framerate,
          };
          const supFallback = await VideoEncoder.isConfigSupported(fallbackConfig).catch(() => null);
          if (supFallback && supFallback.supported) {
            encConfig = fallbackConfig;
          } else {
            throw new Error(
              `WEBCODECS_UNSUPPORTED: VP9 ${encConfig.codec} (${dims.width}x${dims.height}) not supported by browser`
            );
          }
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

      let canvas;
      if (typeof OffscreenCanvas !== "undefined") {
        canvas = new OffscreenCanvas(dims.width, dims.height);
      } else {
        canvas = document.createElement("canvas");
        canvas.width = dims.width;
        canvas.height = dims.height;
      }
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
    // 开启“每次下载前询问保存位置”的用户可能需要十几秒选目录；延迟 60s 再回收 Blob URL。
    setTimeout(() => URL.revokeObjectURL(url), 60000);
  };
})();
