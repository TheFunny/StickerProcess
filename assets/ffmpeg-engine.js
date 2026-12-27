// StickerProcess web engine glue (Route A: ffmpeg.wasm ST core 0.12.10).
// Loaded by src/transcoder/web.rs via injected <script>; all functions on window.
// Contract: stickerFfmpegReady / stickerFfmpegTranscode / stickerFfmpegCancel
//（探测与下载统一在 webcodecs-engine.js：stickerNativeProbe / stickerDownload）
(async function () {
  // 自举：确保 UMD wrapper（定义 FFmpegWASM 全局）已加载——桥接只注入本文件，
  // wrapper 必须由这里兜底加载（classic worker chunk 814.ffmpeg.js 需与其同目录）。
  if (typeof FFmpegWASM === "undefined") {
    try {
      await new Promise((resolve, reject) => {
        const s = document.createElement("script");
        s.src = "ffmpeg.js";
        s.onload = resolve;
        s.onerror = () => {
          s.remove();
          reject(new Error("failed to load ffmpeg.js"));
        };
        document.head.appendChild(s);
      });
    } catch {
      // 避免顶层 async IIFE 产生未捕获 Rejection，留给 Rust 侧 inject_scripts 超时清理并重试。
      return;
    }
  }
  const { FFmpeg } = FFmpegWASM;

  // 单例：core abort 会毒化实例，cancel/abort 后置 null 由下次调用重载。
  // ffmpeg 只在 load 成功后赋值——load 失败不毒化单例，下次调用可重试。
  let ffmpeg = null;
  let loading = null;
  // 正在执行 ff.load() 的未就绪实例：cancel 时可立即 terminate，不等加载结束。
  let loadingFf = null;
  // 核心下载的中止控制器：取消与总超时都 abort 它，挂起的 fetch 随之 reject。
  let loadAbort = null;
  // 每次发起加载或取消递增，防止 ff.load() 已处于 await 阶段时 cancel 漏杀迟到的实例。
  let loadGen = 0;
  // ponytail: 整段下载 300s 总时长上限，不做停滞检测；慢网误杀时再加大或改 reader 停滞计时。
  const CORE_TIMEOUT_MS = 300000;

  function assertFetchOk(res, url) {
    if (!res.ok) {
      throw new Error(`failed to fetch ${url}: HTTP ${res.status}`);
    }
    const type = res.headers?.get("Content-Type") || "";
    if (type.includes("text/html")) {
      throw new Error(`unexpected HTML response for ${url}`);
    }
  }

  async function toBlobURL(url, mime, signal) {
    const res = await fetch(url, { signal });
    assertFetchOk(res, url);
    const b = await res.blob();
    return URL.createObjectURL(new Blob([b], { type: mime }));
  }

  // 流式下载并回报 0..1 进度：32MB core 首载要几秒，进度条不该死在 0。
  // 无 Content-Length/无 ReadableStream 时退化为整块 blob + 一次 100%。
  async function fetchBlobProgress(url, onProgress, signal) {
    const res = await fetch(url, { signal });
    assertFetchOk(res, url);
    const total = Number(res.headers.get("Content-Length")) || 0;
    if (!res.body || !total) {
      const b = await res.blob();
      onProgress(1);
      return b;
    }
    const reader = res.body.getReader();
    const chunks = [];
    let got = 0;
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      chunks.push(value);
      got += value.length;
      onProgress(Math.min(got / total, 1));
    }
    return new Blob(chunks, { type: "application/wasm" });
  }

  // 核心 blob URL 跨取消保留：cancel 只杀 worker，重建时不再重下 29.5MB。
  // ponytail: 代价是 core Blob 常驻内存到页面关闭；内存吃紧时改回 load 后 revoke。
  let coreUrls = null;

  function loadCore(onCoreProgress) {
    if (ffmpeg) return Promise.resolve(ffmpeg);
    if (!loading) {
      const gen = ++loadGen;
      const ctl = new AbortController();
      loadAbort = ctl;
      const timer = setTimeout(() => ctl.abort(new Error("core download timed out")), CORE_TIMEOUT_MS);
      const p = (async () => {
        const noop = () => {};
        const progress = onCoreProgress || noop;
        const { signal } = ctl;
        const fresh = [];
        let ff = null;
        try {
          if (!coreUrls) {
            const coreJsUrl = new URL("ffmpeg-core-st.js", location.href).href;
            const coreWasmUrl = new URL("ffmpeg-core-st.wasm", location.href).href;
            fresh.push(await toBlobURL(coreJsUrl, "text/javascript", signal));
            fresh.push(await fetchBlobProgress(coreWasmUrl, progress, signal)
              .then((b) => URL.createObjectURL(b)));
            if (gen !== loadGen) {
              for (const url of fresh) URL.revokeObjectURL(url);
              throw new Error("cancelled");
            }
            coreUrls = fresh;
          }
          ff = new FFmpeg();
          loadingFf = ff;
          // ST core (no pthreads): no COOP/COEP required.
          // 既向 ff.load 透传 { signal }，又与 abort Promise 竞速，确保 worker 卡住时 cancel 立刻返回。
          const onAbort = new Promise((_, rej) => {
            if (signal.aborted) {
              rej(signal.reason || new Error("cancelled"));
            } else {
              signal.addEventListener(
                "abort",
                () => rej(signal.reason || new Error("cancelled")),
                { once: true },
              );
            }
          });
          await Promise.race([
            ff.load({ coreURL: coreUrls[0], wasmURL: coreUrls[1] }, { signal }),
            onAbort,
          ]);
          if (gen !== loadGen) {
            ff.terminate();
            throw new Error("cancelled");
          }
          ffmpeg = ff;
          return ff;
        } catch (error) {
          // 若在核心已完整缓存后仅因用户取消中断 ff.load()，保留 coreUrls 供下次复用；
          // 否则视为核心可能损坏，撤销全部 URL 并丢弃缓存。
          if (!(gen !== loadGen && coreUrls !== null)) {
            for (const url of coreUrls ?? fresh) URL.revokeObjectURL(url);
            coreUrls = null;
          }
          throw error;
        } finally {
          if (ff && loadingFf === ff) loadingFf = null;
          clearTimeout(timer);
        }
      })();
      loading = p;
      // 只清自己：cancel 后若已开始新一轮加载，旧 promise 的 catch 不能抹掉它
      p.catch(() => { if (loading === p) loading = null; });
    }
    return loading;
  }

  window.stickerFfmpegReady = async (onCoreProgress) => { await loadCore(onCoreProgress); return true; };

  function safeInputName(name) {
    const m = /\.([a-z0-9]+)$/i.exec(name || "");
    const ext = m ? m[1].toLowerCase() : "bin";
    return `in.${ext}`;
  }

  window.stickerFfmpegTranscode = async (
    data,
    name,
    bitrate,
    crf,
    bufsize,
    fps,
    pixFmt,
    decoder,
    vf,
    onProgress,
  ) => {
    // wasm 传入的 data 背靠 wasm.memory.buffer：任何 await 期间只要发生 memory.grow()
    // 就会把原 ArrayBuffer detach，且 ffmpeg.wasm writeFile 会 transfer 所有权——
    // 必须在第一个 await（loadCore）之前同步拷到独立 Uint8Array。
    const inputBytes = new Uint8Array(data).slice();
    const ff = await loadCore();
    const inName = safeInputName(name);
    await ff.writeFile(inName, inputBytes);
    // 单例跨任务复用：exec 结束必须 off，否则监听器随任务数累积，
    // 旧任务的 onProgress 持续向已完行发幽灵进度；同时过滤 NaN/Infinity 防污染进度条。
    const handler = ({ progress }) => {
      if (Number.isFinite(progress)) {
        onProgress(Math.max(0, Math.min(progress, 1)));
      }
    };
    ff.on("progress", handler);
    // 参数镜像 src/transcoder/command.rs::gen_command 视频分支（码率/crf/bufsize/pix_fmt/vf
    // 均由 Rust 单源传入）；两处 web 专属偏离：ST core 无 pthreads 省 -row-mt；
    // deadline/cpu-used 提速——wasm 单线程 VP9 默认 good 档太慢（GIF exec ~10s），
    // realtime+4 约 3×，b:v 约束下画质损失有限（超 256KB 有 runner 收缩重试兜底）。
    // 输入侧解码器（webm VP9 alpha 需 libvpx-vp9）须在 -i 之前；"" = 默认解码。
    const args = [
      ...(decoder ? ["-c:v", decoder] : []),
      "-i", inName,
      ...(vf ? ["-vf", vf] : []),
    ];
    if (fps > 0) args.push("-r", String(fps));
    args.push(
      "-an",
      "-c:v", "libvpx-vp9",
      "-deadline", "realtime",
      "-cpu-used", "4",
      "-pix_fmt", pixFmt,
      "-crf", String(crf),
      "-b:v", String(bitrate),
      "-bufsize", String(bufsize),
      "-f", "webm", "out.webm",
    );
    let out;
    try {
      const code = await ff.exec(args);
      if (code !== 0) throw new Error("ffmpeg exited " + code);
      out = await ff.readFile("out.webm");
    } finally {
      ff.off("progress", handler);
      await ff.deleteFile(inName).catch(() => {});
      await ff.deleteFile("out.webm").catch(() => {});
    }
    return out;
  };

  window.stickerFfmpegCancel = () => {
    loadGen += 1;
    if (loadAbort) loadAbort.abort(new Error("cancelled"));
    if (loadingFf) {
      loadingFf.terminate();
      loadingFf = null;
    }
    if (ffmpeg) ffmpeg.terminate();
    ffmpeg = null;
    loading = null;
  };
})();
