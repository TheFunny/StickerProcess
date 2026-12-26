#!/usr/bin/env node
// Real-browser E2E smoke test for the built StickerProcess Web artifact.
// Zero npm dependencies: drives headless Chrome via DevTools Protocol over
// Node's built-in http/fs/zlib/WebSocket APIs.
//
// Usage:
//   node scripts/smoke-web-e2e.mjs <artifact-dir> [--base-path /StickerProcess/]
//
// What it verifies end-to-end:
//   1. Dioxus WASM app mounts cleanly with zero uncaught exceptions / page errors.
//   2. Compatibility Report reports WebCodecs assets OK (and ffmpeg.wasm assets OK
//      whenever ffmpeg-core-st.wasm is present in the artifact).
//   3. Uploading a synthetic PNG (and a synthetic 2-frame GIF when ffmpeg core is
//      present) probes cleanly and renders task row thumbnails.
//   4. Clicking Run transcodes all tasks to Done (exercising Canvas/WebCodecs and,
//      when core is present, ffmpeg.wasm VP9+alpha + EBML duration patch).
//   5. Opening PreviewModal renders output media and "within limit" comparison.
//   6. Clicking Download All produces a valid non-empty ZIP archive (PK\x03\x04).
//   7. Switching Language in Settings updates <html lang> and UI copy live (zh-CN ↔ en).

import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import zlib from "node:zlib";

function parseArgs(argv) {
  let artifact = "web-dist";
  let basePath = "/StickerProcess/";
  let requireFfmpegCore = false;
  let artifactDir = process.env.E2E_ARTIFACT_DIR || "";
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === "--base-path") {
      basePath = argv[++i] || "/";
    } else if (a === "--require-ffmpeg-core") {
      requireFfmpegCore = true;
    } else if (a === "--artifact-dir") {
      artifactDir = argv[++i] || "";
    } else if (!a.startsWith("--")) {
      artifact = a;
    }
  }
  if (!basePath.startsWith("/")) basePath = "/" + basePath;
  if (!basePath.endsWith("/")) basePath += "/";
  return {
    artifact: path.resolve(artifact),
    basePath,
    requireFfmpegCore,
    artifactDir: artifactDir ? path.resolve(artifactDir) : "",
  };
}

function findChrome() {
  const candidates = [
    process.env.CHROME_BIN,
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    "google-chrome",
    "google-chrome-stable",
    "chromium",
    "chromium-browser",
  ].filter(Boolean);
  for (const bin of candidates) {
    if (bin.includes("/") || bin.includes("\\")) {
      if (fs.existsSync(bin)) return bin;
    } else {
      const paths = (process.env.PATH || "").split(path.delimiter);
      for (const dir of paths) {
        const full = path.join(dir, bin);
        if (fs.existsSync(full)) return full;
      }
    }
  }
  throw new Error("Chrome/Chromium not found (set CHROME_BIN to override)");
}

// ---- Synthetic minimal valid fixtures (zero binary assets needed in git) ----

function crc32(buf) {
  let c = 0xffffffff;
  for (let i = 0; i < buf.length; i++) {
    c ^= buf[i];
    for (let k = 0; k < 8; k++) c = (c >>> 1) ^ (c & 1 ? 0xedb88320 : 0);
  }
  return (c ^ 0xffffffff) >>> 0;
}

function pngChunk(type, data) {
  const out = Buffer.alloc(12 + data.length);
  out.writeUInt32BE(data.length, 0);
  out.write(type, 4, 4, "ascii");
  data.copy(out, 8);
  out.writeUInt32BE(crc32(out.subarray(4, 8 + data.length)), 8 + data.length);
  return out;
}

function makeTestPng(width = 32, height = 32) {
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(width, 0);
  ihdr.writeUInt32BE(height, 4);
  ihdr[8] = 8; // bit depth
  ihdr[9] = 6; // RGBA
  const raw = Buffer.alloc(height * (1 + width * 4));
  for (let y = 0; y < height; y++) {
    const row = y * (1 + width * 4);
    raw[row] = 0;
    for (let x = 0; x < width; x++) {
      const p = row + 1 + x * 4;
      raw[p] = (x * 8) & 0xff;
      raw[p + 1] = (y * 8) & 0xff;
      raw[p + 2] = 180;
      raw[p + 3] = x < 8 && y < 8 ? 0 : 255;
    }
  }
  const idat = zlib.deflateSync(raw);
  return Buffer.concat([
    Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
    pngChunk("IHDR", ihdr),
    pngChunk("IDAT", idat),
    pngChunk("IEND", Buffer.alloc(0)),
  ]);
}

// Pack 3-bit LZW codes (minCodeSize=2) LSB-first into a GIF sub-block.
// Emitting Clear (4) between pixels keeps code width fixed at 3 bits.
function gifLzw2x2(pixels) {
  const codes = [];
  for (const px of pixels) {
    codes.push(4, px & 1);
  }
  codes.push(5); // EOI
  const bytes = [];
  let acc = 0;
  let bits = 0;
  for (const c of codes) {
    acc |= (c & 0x7) << bits;
    bits += 3;
    while (bits >= 8) {
      bytes.push(acc & 0xff);
      acc >>>= 8;
      bits -= 8;
    }
  }
  if (bits > 0) bytes.push(acc & 0xff);
  return [0x02, bytes.length, ...bytes, 0x00];
}

// Valid 2-frame 2x2 GIF89a (each frame 20cs = 0.2s, total 0.4s) with transparency
function makeTestGif() {
  return Buffer.from([
    // Header: GIF89a
    0x47, 0x49, 0x46, 0x38, 0x39, 0x61,
    // Logical Screen Descriptor: 2x2, GCT flag=1, size=0 (2 colors)
    0x02, 0x00, 0x02, 0x00, 0x80, 0x00, 0x00,
    // Global Color Table (2 RGB entries: red, blue)
    0xff, 0x30, 0x30, 0x30, 0x80, 0xff,
    // Netscape looping extension
    0x21, 0xff, 0x0b, 0x4e, 0x45, 0x54, 0x53, 0x43, 0x41, 0x50, 0x45, 0x32, 0x2e, 0x30,
    0x03, 0x01, 0x00, 0x00, 0x00,
    // Frame 1 GCE: delay=20cs (0.2s), transparent index=0
    0x21, 0xf9, 0x04, 0x05, 0x14, 0x00, 0x00, 0x00,
    // Frame 1 Image Descriptor (2x2 at 0,0)
    0x2c, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x02, 0x00, 0x00,
    ...gifLzw2x2([0, 1, 1, 0]),
    // Frame 2 GCE: delay=20cs (0.2s), transparent index=0
    0x21, 0xf9, 0x04, 0x05, 0x14, 0x00, 0x00, 0x00,
    // Frame 2 Image Descriptor (2x2 at 0,0)
    0x2c, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x02, 0x00, 0x00,
    ...gifLzw2x2([1, 0, 0, 1]),
    // Trailer
    0x3b,
  ]);
}

// ---- Minimal static HTTP server mirroring GitHub Pages subpath + 404 fallback ----

const MIME = {
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".mjs": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".wasm": "application/wasm",
  ".png": "image/png",
  ".json": "application/json",
  ".webmanifest": "application/manifest+json",
};

function startServer(artifactDir, basePath) {
  return new Promise((resolve, reject) => {
    const server = http.createServer((req, res) => {
      const u = new URL(req.url, "http://127.0.0.1");
      let pathname = decodeURIComponent(u.pathname);
      if (!pathname.startsWith(basePath)) {
        res.writeHead(404);
        res.end("not found");
        return;
      }
      let rel = pathname.slice(basePath.length);
      if (!rel || rel.endsWith("/")) rel += "index.html";
      const filePath = path.resolve(artifactDir, rel);
      if (!filePath.startsWith(artifactDir)) {
        res.writeHead(403);
        res.end("forbidden");
        return;
      }
      const serve = (target, status = 200) => {
        const stat = fs.statSync(target);
        const ext = path.extname(target).toLowerCase();
        res.writeHead(status, {
          "Content-Type": MIME[ext] || "application/octet-stream",
          "Content-Length": String(stat.size),
          "Cache-Control": "no-store",
        });
        if (req.method === "HEAD") {
          res.end();
        } else {
          fs.createReadStream(target).pipe(res);
        }
      };
      if (fs.existsSync(filePath) && fs.statSync(filePath).isFile()) {
        serve(filePath, 200);
      } else {
        const fallback = path.join(artifactDir, "404.html");
        if (fs.existsSync(fallback)) {
          serve(fallback, 404);
        } else {
          res.writeHead(404);
          res.end("not found");
        }
      }
    });
    server.on("error", reject);
    server.listen(0, "127.0.0.1", () => {
      resolve({ server, port: server.address().port });
    });
  });
}

// ---- Minimal Chrome DevTools Protocol client over Node's built-in WebSocket ----

class CdpClient {
  constructor(ws) {
    this.ws = ws;
    this.nextId = 1;
    this.pending = new Map();
    this.listeners = new Map();
    ws.addEventListener("message", (ev) => {
      const msg = JSON.parse(String(ev.data));
      if (msg.id) {
        const p = this.pending.get(msg.id);
        if (p) {
          this.pending.delete(msg.id);
          if (msg.error) p.reject(new Error(`${msg.error.code}: ${msg.error.message}`));
          else p.resolve(msg.result);
        }
      } else if (msg.method) {
        const fns = this.listeners.get(msg.method);
        if (fns) for (const fn of fns) fn(msg.params);
      }
    });
  }

  on(method, fn) {
    if (!this.listeners.has(method)) this.listeners.set(method, []);
    this.listeners.get(method).push(fn);
  }

  send(method, params = {}) {
    const id = this.nextId++;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      this.ws.send(JSON.stringify({ id, method, params }));
    });
  }

  async eval(expression) {
    const res = await this.send("Runtime.evaluate", {
      expression,
      awaitPromise: true,
      returnByValue: true,
    });
    if (res.exceptionDetails) {
      throw new Error(
        `JS exception: ${res.exceptionDetails.text} ${res.exceptionDetails.exception?.description || ""}`
      );
    }
    return res.result?.value;
  }

  async waitFor(description, expression, timeoutMs = 30000) {
    const deadline = Date.now() + timeoutMs;
    let last;
    while (Date.now() < deadline) {
      last = await this.eval(expression);
      if (last) return last;
      await new Promise((r) => setTimeout(r, 150));
    }
    throw new Error(`Timed out after ${timeoutMs}ms waiting for: ${description} (last=${JSON.stringify(last)})`);
  }

  close() {
    this.ws.close();
  }
}

async function launchChrome(chromeBin, profileDir) {
  const proc = spawn(
    chromeBin,
    [
      "--headless=new",
      "--no-sandbox",
      "--disable-gpu",
      "--disable-dev-shm-usage",
      "--no-first-run",
      "--no-default-browser-check",
      "--lang=en-US",
      "--remote-debugging-port=0",
      `--user-data-dir=${profileDir}`,
      "about:blank",
    ],
    { stdio: ["ignore", "pipe", "pipe"] }
  );
  let stderr = "";
  const wsUrl = await new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      reject(new Error(`Chrome did not expose DevTools port within 15s.\n${stderr}`));
    }, 15000);
    proc.stderr.on("data", (chunk) => {
      stderr += chunk.toString("utf8");
      const m = stderr.match(/DevTools listening on (ws:\/\/[^\s]+)/);
      if (m) {
        clearTimeout(timer);
        resolve(m[1]);
      }
    });
    proc.on("exit", (code) => {
      clearTimeout(timer);
      reject(new Error(`Chrome exited early (${code}).\n${stderr}`));
    });
  });

  // Fetch page target WebSocket URL from /json/list
  const httpBase = wsUrl.replace(/^ws:\/\//, "http://").replace(/\/devtools\/.*$/, "");
  let pageWs = null;
  for (let i = 0; i < 30; i++) {
    const targets = await (await fetch(`${httpBase}/json/list`)).json();
    const page = targets.find((t) => t.type === "page" && t.webSocketDebuggerUrl);
    if (page) {
      pageWs = page.webSocketDebuggerUrl;
      break;
    }
    await new Promise((r) => setTimeout(r, 100));
  }
  assert.ok(pageWs, "Could not find Chrome page DevTools target");

  const ws = new WebSocket(pageWs);
  await new Promise((resolve, reject) => {
    ws.addEventListener("open", resolve, { once: true });
    ws.addEventListener("error", reject, { once: true });
  });
  return { proc, cdp: new CdpClient(ws) };
}

async function main() {
  const { artifact, basePath, requireFfmpegCore, artifactDir } = parseArgs(process.argv.slice(2));
  assert.ok(fs.existsSync(path.join(artifact, "index.html")), `missing ${artifact}/index.html`);

  const hasFfmpegCore = fs.existsSync(path.join(artifact, "ffmpeg-core-st.wasm"));
  if (requireFfmpegCore) {
    assert.ok(hasFfmpegCore, `missing ${artifact}/ffmpeg-core-st.wasm (--require-ffmpeg-core set)`);
  }

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "stp-e2e-"));
  const profileDir = path.join(tmpDir, "chrome-profile");
  const downloadDir = path.join(tmpDir, "downloads");
  fs.mkdirSync(downloadDir, { recursive: true });

  const pngPath = path.join(tmpDir, "sample.png");
  const gifPath = path.join(tmpDir, "anim.gif");
  fs.writeFileSync(pngPath, makeTestPng(32, 32));
  fs.writeFileSync(gifPath, makeTestGif());

  const { server, port } = await startServer(artifact, basePath);
  const chromeBin = findChrome();
  let chromeProc = null;
  let cdp = null;
  const pageErrors = [];
  const consoleErrors = [];

  try {
    const launched = await launchChrome(chromeBin, profileDir);
    chromeProc = launched.proc;
    cdp = launched.cdp;

    await cdp.send("Page.enable");
    await cdp.send("Runtime.enable");
    await cdp.send("DOM.enable");
    // macOS Chrome 会忽略 --lang=en-US 启动参数；通过 CDP 固定 navigator.language，
    // 确保非英语宿主本机跑 E2E 时首屏默认命中英文，随后第 7 步再专门测 zh-CN ↔ en 切换。
    await cdp.send("Page.addScriptToEvaluateOnNewDocument", {
      source: `Object.defineProperty(navigator, 'language', { get: () => 'en-US', configurable: true });`,
    });
    await cdp.send("Browser.setDownloadBehavior", {
      behavior: "allow",
      downloadPath: downloadDir,
      eventsEnabled: true,
    });

    cdp.on("Runtime.exceptionThrown", (params) => {
      pageErrors.push(params.exceptionDetails?.exception?.description || params.exceptionDetails?.text || "unknown exception");
    });
    cdp.on("Runtime.consoleAPICalled", (params) => {
      if (params.type === "error") {
        consoleErrors.push((params.args || []).map((a) => a.value ?? a.description ?? "").join(" "));
      }
    });

    const url = `http://127.0.0.1:${port}${basePath}`;
    console.log(`[e2e] opening ${url} (ffmpeg-core=${hasFfmpegCore})`);
    await cdp.send("Page.navigate", { url });

    // 1. App mounted cleanly + PWA assets (manifest.webmanifest & sw.js) reachable
    await cdp.waitFor(
      "Dioxus app mount",
      `Boolean(document.querySelector('.app') && document.body.innerText.includes('Drop files here'))`,
      20000
    );
    const pwaCheck = await cdp.eval(`(async () => {
      const mRes = await fetch('manifest.webmanifest');
      const mJson = mRes.ok ? await mRes.json() : null;
      const swRes = await fetch('sw.js');
      const swCt = (swRes.headers.get('content-type') || '').toLowerCase();
      return {
        manifestOk: mRes.ok && mJson?.short_name === 'StickerProcess',
        swOk: swRes.ok && swCt.includes('javascript'),
      };
    })()`);
    assert.ok(pwaCheck?.manifestOk, `manifest.webmanifest invalid or unreachable: ${JSON.stringify(pwaCheck)}`);
    assert.ok(pwaCheck?.swOk, `sw.js unreachable or wrong content-type: ${JSON.stringify(pwaCheck)}`);
    console.log("[e2e] 1/7 app mounted & PWA assets verified");

    // 2. Compatibility Report: verify asset reachability
    await cdp.eval(`document.getElementById('more-btn').click()`);
    await cdp.waitFor(
      "Compatibility Report menu item",
      `(() => {
        const btn = [...document.querySelectorAll('.menu-item')].find(b => b.textContent.includes('Compatibility Report'));
        if (btn) { btn.click(); return true; }
        return false;
      })()`,
      5000
    );
    const assetSummary = await cdp.waitFor(
      "Compatibility Report rows",
      `(() => {
        const rows = [...document.querySelectorAll('.compat-row')].map(r => r.innerText.replace(/\\s+/g, ' ').trim());
        const wc = rows.find(r => r.includes('WebCodecs assets'));
        const ff = rows.find(r => r.includes('ffmpeg.wasm assets'));
        return wc && ff ? { wc, ff } : null;
      })()`,
      15000
    );
    assert.ok(assetSummary.wc.includes("OK"), `WebCodecs assets not OK: ${assetSummary.wc}`);
    if (hasFfmpegCore) {
      assert.ok(assetSummary.ff.includes("OK"), `ffmpeg.wasm assets not OK: ${assetSummary.ff}`);
    }
    await cdp.eval(`document.querySelector('[aria-label="Close compatibility report"]')?.click()`);
    console.log("[e2e] 2/7 compatibility report verified");

    // 3. Upload fixtures via #add-file-input
    const filesToUpload = hasFfmpegCore ? [pngPath, gifPath] : [pngPath];
    const doc = await cdp.send("DOM.getDocument", { depth: -1 });
    const inputNode = await cdp.send("DOM.querySelector", {
      nodeId: doc.root.nodeId,
      selector: "#add-file-input",
    });
    assert.ok(inputNode.nodeId, "Missing #add-file-input");
    await cdp.send("DOM.setFileInputFiles", {
      nodeId: inputNode.nodeId,
      files: filesToUpload,
    });

    await cdp.waitFor(
      `${filesToUpload.length} probed Pending tasks with thumbnails`,
      `(() => {
        const rows = [...document.querySelectorAll('.task-row')];
        if (rows.length !== ${filesToUpload.length}) return false;
        const allPending = rows.every(r => r.querySelector('.badge')?.textContent?.trim() === 'Pending');
        const allThumbs = rows.every(r => {
          const img = r.querySelector('.row-thumb-img');
          return img && img.getAttribute('src')?.startsWith('data:image/');
        });
        return allPending && allThumbs;
      })()`,
      20000
    );
    console.log(`[e2e] 3/7 uploaded & probed ${filesToUpload.length} task(s) with thumbnails`);

    // 4. Click Run and wait for all tasks to become Done
    await cdp.eval(`document.querySelector('.run-slot').click()`);
    const badges = await cdp.waitFor(
      "all tasks Done",
      `(() => {
        const rows = [...document.querySelectorAll('.task-row')];
        const states = rows.map(r => r.querySelector('.badge')?.textContent?.trim());
        if (states.some(s => s === 'Failed' || s === 'Over limit')) {
          const errs = rows.map(r => r.querySelector('.row-error')?.textContent || '');
          throw new Error('Transcode failed: ' + JSON.stringify({ states, errs }));
        }
        return states.length === ${filesToUpload.length} && states.every(s => s === 'Done') ? states : false;
      })()`,
      hasFfmpegCore ? 90000 : 30000
    );
    assert.equal(badges.length, filesToUpload.length);
    console.log(`[e2e] 4/7 transcoded ${badges.length} task(s) to Done`);

    // 5. Open PreviewModal and verify output renders within limit
    await cdp.eval(`document.querySelector('.task-row .row-open').click()`);
    const compareText = await cdp.waitFor(
      "PreviewModal output comparison",
      `(() => {
        const modal = document.querySelector('.preview-modal');
        if (!modal) return false;
        const hasOut = Boolean(modal.querySelectorAll('.preview-pane')[1]?.querySelector('img, video'));
        const text = modal.innerText;
        return hasOut && text.includes('within limit') ? text : false;
      })()`,
      10000
    );
    assert.ok(compareText.includes("within limit"));
    await cdp.eval(`document.querySelector('[aria-label="Close preview"]')?.click()`);
    console.log("[e2e] 5/7 preview modal verified");

    // 6. Click Download All and verify valid ZIP file is written
    await cdp.eval(`document.querySelector('.summary-download').click()`);
    const zipFile = await new Promise((resolve, reject) => {
      const deadline = Date.now() + 15000;
      const poll = () => {
        const files = fs.readdirSync(downloadDir).filter((f) => f.endsWith(".zip"));
        if (files.length > 0) {
          const full = path.join(downloadDir, files[0]);
          if (fs.statSync(full).size >= 22) return resolve(full);
        }
        if (Date.now() > deadline) return reject(new Error("Timed out waiting for Download All .zip"));
        setTimeout(poll, 100);
      };
      poll();
    });
    const zipBytes = fs.readFileSync(zipFile);
    assert.deepEqual(
      [...zipBytes.subarray(0, 4)],
      [0x50, 0x4b, 0x03, 0x04],
      "Downloaded archive must begin with ZIP local header PK\\x03\\x04"
    );
    const zipText = zipBytes.toString("latin1");
    assert.ok(zipText.includes(".png"), "ZIP archive must contain transcoded .png");
    if (hasFfmpegCore) {
      assert.ok(zipText.includes(".webm"), "ZIP archive must contain transcoded .webm");
    }
    console.log(`[e2e] 6/7 Download All ZIP verified (${zipBytes.length} bytes)`);

    // 7. Language switching in Settings: en -> zh-CN -> en
    await cdp.eval(`document.getElementById('settings-btn').click()`);
    await cdp.waitFor(
      "Settings language selector",
      `Boolean(document.querySelector('select[aria-label="Interface language"]'))`,
      5000
    );
    await cdp.eval(`(() => {
      const sel = document.querySelector('select[aria-label="Interface language"]');
      sel.value = 'zh-CN';
      sel.dispatchEvent(new Event('change', { bubbles: true }));
    })()`);
    await cdp.waitFor(
      "UI switched to zh-CN",
      `document.documentElement.lang === 'zh-CN' && document.querySelector('.modal-title')?.textContent?.trim() === '设置' && document.querySelector('.run-slot')?.textContent?.trim() === '开始转换'`,
      5000
    );
    await cdp.eval(`(() => {
      const sel = document.querySelector('select[aria-label="界面语言"]');
      sel.value = 'en';
      sel.dispatchEvent(new Event('change', { bubbles: true }));
    })()`);
    await cdp.waitFor(
      "UI switched back to en",
      `document.documentElement.lang === 'en' && document.querySelector('.modal-title')?.textContent?.trim() === 'Settings' && document.querySelector('.run-slot')?.textContent?.trim() === 'Run'`,
      5000
    );
    await cdp.eval(`document.querySelector('[aria-label="Close settings"]')?.click()`);
    console.log("[e2e] 7/7 language switching verified (en -> zh-CN -> en)");

    assert.deepEqual(pageErrors, [], `Unexpected page errors: ${JSON.stringify(pageErrors)}`);
    assert.deepEqual(consoleErrors, [], `Unexpected console errors: ${JSON.stringify(consoleErrors)}`);
    console.log("[e2e] ALL CHECKS PASSED");
  } catch (err) {
    if (artifactDir && cdp) {
      try {
        fs.mkdirSync(artifactDir, { recursive: true });
        const shot = await cdp.send("Page.captureScreenshot", { format: "png" });
        if (shot?.data) {
          fs.writeFileSync(path.join(artifactDir, "failure-screenshot.png"), Buffer.from(shot.data, "base64"));
        }
        const diag = await cdp.eval(`({
          url: location.href,
          title: document.title,
          lang: document.documentElement.lang,
          bodyText: (document.body?.innerText || '').slice(0, 4000),
        })`).catch(() => null);
        fs.writeFileSync(
          path.join(artifactDir, "failure-debug.json"),
          JSON.stringify({ error: String(err?.stack || err), pageErrors, consoleErrors, page: diag }, null, 2)
        );
        console.error(`[e2e] saved failure diagnostics to ${artifactDir}`);
      } catch (diagErr) {
        console.error("[e2e] failed to capture diagnostics:", diagErr);
      }
    }
    throw err;
  } finally {
    cdp?.close();
    if (chromeProc && chromeProc.exitCode === null) {
      const exited = new Promise((resolve) => chromeProc.once("exit", resolve));
      chromeProc.kill("SIGTERM");
      await Promise.race([
        exited,
        new Promise((resolve) =>
          setTimeout(() => {
            if (chromeProc.exitCode === null) chromeProc.kill("SIGKILL");
            resolve();
          }, 2000)
        ),
      ]);
    }
    server.close();
    try {
      fs.rmSync(tmpDir, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
    } catch {
      // ignore lingering Chrome profile locks on temp cleanup
    }
  }
}

main().catch((err) => {
  console.error("[e2e] FAILED:", err);
  process.exit(1);
});
