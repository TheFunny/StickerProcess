//! `preview://` 自定义协议（Phase D 双轨制的"大文件轨"）。
//!
//! WebView2 把名为 `preview` 的自定义协议映射为 `http://preview./…`，
//! 本模块提供 URL 构造与请求 handler：按扩展名给 MIME、支持 HTTP Range
//! （视频拖动必需）、按需读盘（配合 OS 页缓存，无需自建缓存层）。
//!
//! 安全性：URL 携带 percent-encoded 的本机路径；除仅注册在本进程 WebView 内外，
//! handler 还会核对当前任务队列的路径白名单（`ALLOWED_PATHS`），非队列输入/输出
//! 路径一律 403 Forbidden，防 WebView 侧任意文件探测/读取。

use dioxus::desktop::{Config, wry};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use wry::http::header::{
    ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS,
};
use wry::http::{Request as HttpRequest, Response as HttpResponse, StatusCode};

/// Windows 下 wry 对自定义协议的 workaround 前缀（`{http}://{name}.`）。
#[cfg(target_os = "windows")]
pub const URL_PREFIX: &str = "http://preview.";
/// macOS (WKWebView) / Linux 下 wry 使用原生自定义 scheme。
#[cfg(not(target_os = "windows"))]
pub const URL_PREFIX: &str = "preview://";

fn normalize_path_checked(path: &Path) -> (PathBuf, bool) {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return (canon, true);
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && !parent.as_os_str().is_empty()
        && let Ok(canon_parent) = std::fs::canonicalize(parent)
    {
        return (canon_parent.join(name), true);
    }
    (path.to_path_buf(), false)
}

fn normalize_path(path: &Path) -> PathBuf {
    normalize_path_checked(path).0
}

struct AllowListState {
    allowed: HashSet<PathBuf>,
    /// 已解析路径的缓存（仅保留仍在队列中的原始路径，避免增删单条任务时对整表重复 canonicalize）。
    resolved_cache: HashMap<PathBuf, PathBuf>,
}

struct AllowList(RwLock<AllowListState>);

impl AllowList {
    fn new() -> Self {
        Self(RwLock::new(AllowListState {
            allowed: HashSet::new(),
            resolved_cache: HashMap::new(),
        }))
    }

    fn sync<I, P>(&self, paths: I)
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        let mut next_allowed = HashSet::new();
        let mut next_cache = HashMap::new();
        let mut uncached = Vec::new();

        {
            let guard = self.0.read().ok();
            for raw in paths {
                let raw_path = raw.as_ref();
                if raw_path.as_os_str().is_empty() {
                    continue;
                }
                if let Some(canon) = guard.as_ref().and_then(|g| g.resolved_cache.get(raw_path)) {
                    next_allowed.insert(canon.clone());
                    next_cache.insert(raw_path.to_path_buf(), canon.clone());
                } else {
                    uncached.push(raw_path.to_path_buf());
                }
            }
        }

        for raw_path in uncached {
            let (norm, resolved) = normalize_path_checked(&raw_path);
            if resolved {
                next_cache.insert(raw_path, norm.clone());
            }
            next_allowed.insert(norm);
        }

        if let Ok(mut guard) = self.0.write() {
            guard.allowed = next_allowed;
            guard.resolved_cache = next_cache;
        }
    }

    #[cfg(test)]
    fn insert(&self, path: &Path) {
        let (norm, resolved) = normalize_path_checked(path);
        if let Ok(mut guard) = self.0.write() {
            if resolved {
                guard
                    .resolved_cache
                    .insert(path.to_path_buf(), norm.clone());
            }
            guard.allowed.insert(norm);
        }
    }

    /// 校验路径是否在白名单中，并返回已规范化的真实路径（避免后续重用原始路径引入 TOCTOU）。
    fn resolve(&self, path: &Path) -> Option<PathBuf> {
        let norm = normalize_path(path);
        self.0
            .read()
            .ok()
            .filter(|guard| guard.allowed.contains(&norm))
            .map(|_| norm)
    }
}

fn global_allowlist() -> &'static AllowList {
    static ALLOWED_PATHS: OnceLock<AllowList> = OnceLock::new();
    ALLOWED_PATHS.get_or_init(AllowList::new)
}

const MAX_THUMB_CACHE: usize = 256;
const THUMB_DIM: u32 = 64;

/// 有界 FIFO 缩略图缓存：满容量时逐出最旧条目，避免整表清空引起滚动重载风暴。
struct ThumbCache {
    max_entries: usize,
    entries: HashMap<PathBuf, Vec<u8>>,
    order: VecDeque<PathBuf>,
}

impl ThumbCache {
    fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&self, key: &Path) -> Option<Vec<u8>> {
        self.entries.get(key).cloned()
    }

    fn insert(&mut self, key: PathBuf, png: Vec<u8>) {
        if self.entries.contains_key(&key) {
            self.order.retain(|existing| existing != &key);
        } else {
            while self.entries.len() >= self.max_entries {
                if let Some(evicted) = self.order.pop_front() {
                    self.entries.remove(&evicted);
                } else {
                    break;
                }
            }
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, png);
    }

    fn retain(&mut self, mut keep: impl FnMut(&PathBuf) -> bool) {
        self.entries.retain(|k, _| keep(k));
        self.order.retain(|k| self.entries.contains_key(k));
    }
}

fn thumb_cache() -> &'static RwLock<ThumbCache> {
    static CACHE: OnceLock<RwLock<ThumbCache>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(ThumbCache::new(MAX_THUMB_CACHE)))
}

/// 限制同时运行的缩略图 FFmpeg 解码数量，防止拖入大量视频时打满 tokio blocking 线程池、饿死探测与转码。
fn thumb_semaphore() -> &'static tokio::sync::Semaphore {
    static SEM: OnceLock<tokio::sync::Semaphore> = OnceLock::new();
    SEM.get_or_init(|| {
        let limit = std::thread::available_parallelism()
            .map_or(2, |n| n.get())
            .clamp(2, 4);
        tokio::sync::Semaphore::new(limit)
    })
}

/// 同一路径缩略图解码的并发去重锁：同一视频被重复请求时仅解码一次，后续请求直接复用缓存。
fn thumb_inflight_lock(key: &Path) -> Arc<Mutex<()>> {
    static INFLIGHT: OnceLock<Mutex<HashMap<PathBuf, std::sync::Weak<Mutex<()>>>>> =
        OnceLock::new();
    let map = INFLIGHT.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.get(key).and_then(std::sync::Weak::upgrade) {
        return existing;
    }
    guard.retain(|_, v| v.strong_count() > 0);
    let lock = Arc::new(Mutex::new(()));
    guard.insert(key.to_path_buf(), Arc::downgrade(&lock));
    lock
}

/// 用当前队列中全部任务的输入与输出路径替换 `preview://` 访问白名单，并同步回收已离队缩略图缓存。
pub fn sync_allowed<I, P>(paths: I)
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    let allowlist = global_allowlist();
    allowlist.sync(paths);
    if let (Ok(allow), Ok(mut cache)) = (allowlist.0.read(), thumb_cache().write()) {
        cache.retain(|k| allow.allowed.contains(k));
    }
}

/// 为本地文件构造预览 URL。
pub fn media_url(path: &Path) -> String {
    format!(
        "{}media?p={}",
        URL_PREFIX,
        percent_encode(&path.to_string_lossy())
    )
}

/// 为任务行构造缩略图 URL：图片/动图直连 `media_url`（由浏览器 `<img>` 懒加载），
/// 视频容器（mp4/webm）走 `&thumb=1` 服务端首帧 PNG 缩略图，避免列表里挂几十个 `<video>`。
pub fn thumb_url(path: &Path) -> String {
    let is_video_container = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("mp4") || e.eq_ignore_ascii_case("webm"));
    if is_video_container {
        format!("{}&thumb=1", media_url(path))
    } else {
        media_url(path)
    }
}

/// 注册到 `Config`；读盘放在 tokio 阻塞线程，避免卡 UI。
/// 缩略图请求先过 `thumb_semaphore()` 限流再进入阻塞线程池。
pub fn register(config: Config) -> Config {
    config.with_asynchronous_custom_protocol("preview", |_id, request, responder| {
        tokio::spawn(async move {
            let is_thumb = query_param(request.uri().query(), "thumb").as_deref() == Some("1");
            let _permit = if is_thumb {
                thumb_semaphore().acquire().await.ok()
            } else {
                None
            };
            let response = tokio::task::spawn_blocking(move || handle(request))
                .await
                .unwrap_or_else(|_| not_found());
            responder.respond(response);
        });
    })
}

/// 协议入口：解析 query、核对队列白名单、构造响应。
fn handle(request: HttpRequest<Vec<u8>>) -> HttpResponse<Cow<'static, [u8]>> {
    handle_with(request, global_allowlist(), thumb_cache())
}

fn handle_with(
    request: HttpRequest<Vec<u8>>,
    allowlist: &AllowList,
    thumbs: &RwLock<ThumbCache>,
) -> HttpResponse<Cow<'static, [u8]>> {
    let Some(raw_path) = query_param(request.uri().query(), "p").map(PathBuf::from) else {
        return not_found();
    };
    // 在扩展名/metadata 之前先查白名单，并复用其规范化路径（消除 TOCTOU）。
    let Some(path) = allowlist.resolve(&raw_path) else {
        return forbidden();
    };
    let Some(mime) = mime_for(&path) else {
        return not_found();
    };
    if query_param(request.uri().query(), "thumb").as_deref() == Some("1") {
        if let Some(cached) = thumbs.read().ok().and_then(|g| g.get(&path)) {
            return full("image/png", cached);
        }
        let path_lock = thumb_inflight_lock(&path);
        let _inflight_guard = path_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = thumbs.read().ok().and_then(|g| g.get(&path)) {
            return full("image/png", cached);
        }
        return match crate::transcoder::render_video_thumbnail(&path, THUMB_DIM) {
            Ok(png) => {
                if let Ok(mut cache) = thumbs.write() {
                    cache.insert(path, png.clone());
                }
                full("image/png", png)
            }
            Err(_) => not_found(),
        };
    }
    let Ok(file) = std::fs::File::open(&path) else {
        return not_found();
    };
    let Ok(meta) = file.metadata() else {
        return not_found();
    };
    // 仅允许常规文件，拒绝目录、命名管道（FIFO）等非常规节点阻塞读线程。
    if !meta.is_file() {
        return not_found();
    }
    let total = meta.len();

    // 图片（<img>）一律整文件：即便携带 Range 也不截段，否则 8 MiB 窗口会切出
    // 残缺 PNG/APNG（破图）。视频（<video>）才用 Range 分段，窗口上限照旧。
    let range = request
        .headers()
        .get("range")
        .filter(|_| !mime.starts_with("image/"));
    if let Some(value) = range {
        let range = value
            .to_str()
            .ok()
            .and_then(|header| parse_range(Some(header), total));
        return match range {
            Some((start, end)) => match read_slice(file, start, end) {
                Some(data) => partial(mime, data, start, end, total),
                None => not_found(),
            },
            None => range_not_satisfiable(total),
        };
    }

    // wry 的自定义协议响应体必须整体交给 responder；图片无 Range，按整文件
    // 返回，超过 MAX_FULL 才 413（并用 take(MAX_FULL + 1) 有界读取，防持续增长文件撑爆内存）。
    if total > MAX_FULL {
        return payload_too_large();
    }
    match read_bounded(file, MAX_FULL) {
        Ok(Some(data)) => full(mime, data),
        Ok(None) => payload_too_large(),
        Err(_) => not_found(),
    }
}

type Body = Vec<u8>;

/// Range 响应的单次窗口上限：Chromium/WebView2 对 `<video>` 常发 `bytes=0-`，
/// 只返回这一段，避免 GB 级文件一次分配。
const MAX_WINDOW: u64 = 8 * 1024 * 1024;
/// 无 Range 的整文件响应上限。图片 `<img>` 不发 Range，必须整文件交给 wry；
/// 原先与 MAX_WINDOW 共用 8 MiB，导致 >8 MiB 的动画 APNG 输入 413 成破图。
const MAX_FULL: u64 = 64 * 1024 * 1024;

fn full(mime: &'static str, data: Body) -> HttpResponse<Cow<'static, [u8]>> {
    let mut builder = HttpResponse::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, mime)
        .header(CONTENT_LENGTH, data.len() as u64)
        .header(X_CONTENT_TYPE_OPTIONS, "nosniff");
    if !mime.starts_with("image/") {
        builder = builder.header(ACCEPT_RANGES, "bytes");
    }
    builder.body(Cow::Owned(data)).unwrap()
}

fn partial(
    mime: &'static str,
    data: Body,
    start: u64,
    end: u64,
    total: u64,
) -> HttpResponse<Cow<'static, [u8]>> {
    HttpResponse::builder()
        .status(StatusCode::PARTIAL_CONTENT)
        .header(CONTENT_TYPE, mime)
        .header(CONTENT_LENGTH, end - start + 1)
        .header(CONTENT_RANGE, format!("bytes {start}-{end}/{total}"))
        .header(ACCEPT_RANGES, "bytes")
        .header(X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Cow::Owned(data))
        .unwrap()
}

fn error(status: StatusCode) -> HttpResponse<Cow<'static, [u8]>> {
    HttpResponse::builder()
        .status(status)
        .header(CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Cow::Borrowed(&b"request failed"[..]))
        .unwrap()
}

fn not_found() -> HttpResponse<Cow<'static, [u8]>> {
    error(StatusCode::NOT_FOUND)
}

fn forbidden() -> HttpResponse<Cow<'static, [u8]>> {
    error(StatusCode::FORBIDDEN)
}

fn payload_too_large() -> HttpResponse<Cow<'static, [u8]>> {
    error(StatusCode::PAYLOAD_TOO_LARGE)
}

fn range_not_satisfiable(total: u64) -> HttpResponse<Cow<'static, [u8]>> {
    HttpResponse::builder()
        .status(StatusCode::RANGE_NOT_SATISFIABLE)
        .header(CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(CONTENT_RANGE, format!("bytes */{total}"))
        .header(X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Cow::Borrowed(&b"range not satisfiable"[..]))
        .unwrap()
}

/// 解析单段 `Range: bytes=start-end` / `bytes=start-`。
/// 无 Range 返回 None；非法、越界或多段 Range 也返回 None，由 handler 回答 416。
fn parse_range(header: Option<&str>, total: u64) -> Option<(u64, u64)> {
    let header = header?;
    let spec = header.strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (start_s, end_s) = spec.split_once('-')?;
    let start: u64 = start_s.trim().parse().ok()?;
    if start >= total {
        return None;
    }
    let end_s = end_s.trim();
    let end = if end_s.is_empty() {
        total - 1
    } else {
        end_s.parse::<u64>().ok()?.min(total - 1)
    };
    let end = end.min(start.saturating_add(MAX_WINDOW - 1));
    if end < start {
        return None;
    }
    Some((start, end))
}

fn read_bounded(file: std::fs::File, max_bytes: u64) -> std::io::Result<Option<Body>> {
    use std::io::Read;
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        Ok(None)
    } else {
        Ok(Some(buf))
    }
}

fn read_slice(mut file: std::fs::File, start: u64, end: u64) -> Option<Body> {
    use std::io::{Read, Seek, SeekFrom};
    file.seek(SeekFrom::Start(start)).ok()?;
    let len = usize::try_from(end - start + 1).ok()?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

fn mime_for(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    crate::media::mime_for_ext(&ext)
}

/// 极简 query 参数提取：`?key=value`（本协议足够）。
fn query_param(query: Option<&str>, key: &str) -> Option<String> {
    for pair in query?.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            return Some(percent_decode(v));
        }
    }
    None
}

/// 编码保留集：RFC3986 unreserved（`-_.~` 已在 NON_ALPHANUMERIC 之外……不，
/// NON_ALPHANUMERIC 编码除字母数字外的一切，故逐个 remove 出不编码的字符）+
/// 路径现场需要的 `\` 与 `:`——URL 只在本进程 WebView 内往返，保持可读。
const PATH_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~')
    .remove(b'\\')
    .remove(b':');

pub fn percent_encode(raw: &str) -> String {
    utf8_percent_encode(raw, PATH_SET).to_string()
}

pub fn percent_decode(encoded: &str) -> String {
    percent_decode_str(encoded).decode_utf8_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_path_with_chinese_and_spaces() {
        let raw = r"D:\out put\目录\2026-08-25-214201.604.png";
        let encoded = percent_encode(raw);
        assert!(!encoded.contains(' '));
        assert_eq!(percent_decode(&encoded), raw);
    }

    #[test]
    fn range_parsing() {
        assert_eq!(parse_range(Some("bytes=0-99"), 1000), Some((0, 99)));
        assert_eq!(parse_range(Some("bytes=500-"), 1000), Some((500, 999)));
        assert_eq!(parse_range(Some("bytes=900-2000"), 1000), Some((900, 999)));
        assert_eq!(parse_range(Some("bytes=1000-"), 1000), None); // 越界
        assert_eq!(parse_range(None, 1000), None);
        assert_eq!(parse_range(Some("malformed"), 1000), None);
        // 后缀式、多段和反向 Range 都不支持；handler 会回答 416，不能退化成全量 200。
        assert_eq!(parse_range(Some("bytes=-500"), 1000), None);
        assert_eq!(parse_range(Some("bytes=0-9,20-29"), 1000), None);
        assert_eq!(parse_range(Some("bytes=500-100"), 1000), None);
        assert_eq!(parse_range(Some("bytes=0-abc"), 1000), None);
    }

    fn request(path: &Path, range: Option<&str>) -> HttpRequest<Vec<u8>> {
        let mut builder = HttpRequest::builder().uri(format!(
            "{}media?p={}",
            URL_PREFIX,
            percent_encode(&path.to_string_lossy())
        ));
        if let Some(value) = range {
            builder = builder.header("range", value);
        }
        builder.body(Vec::new()).unwrap()
    }

    fn handle_test(
        req: HttpRequest<Vec<u8>>,
        allow: &AllowList,
    ) -> HttpResponse<Cow<'static, [u8]>> {
        let cache = RwLock::new(ThumbCache::new(8));
        handle_with(req, allow, &cache)
    }

    #[test]
    fn handle_bounds_full_and_range_responses() {
        // Range 分段只对视频生效（图片整文件，见 image_ignores_range_and_serves_full_file）
        let file = crate::test_support::TempPath::file("preview", "webm");
        let path = file.path();
        std::fs::write(path, b"0123456789").unwrap();
        let allow = AllowList::new();
        allow.insert(path);

        let full = handle_test(request(path, None), &allow);
        assert_eq!(full.status(), StatusCode::OK);
        assert_eq!(full.body().as_ref(), b"0123456789");

        let url_ver = HttpRequest::builder()
            .uri(format!("{}&v=12345", media_url(path)))
            .body(Vec::new())
            .unwrap();
        let full_ver = handle_test(url_ver, &allow);
        assert_eq!(full_ver.status(), StatusCode::OK);
        assert_eq!(full_ver.body().as_ref(), b"0123456789");

        let partial = handle_test(request(path, Some("bytes=2-5")), &allow);
        assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(partial.body().as_ref(), b"2345");
        assert_eq!(partial.headers()[CONTENT_RANGE], "bytes 2-5/10");

        let invalid = handle_test(request(path, Some("bytes=-5")), &allow);
        assert_eq!(invalid.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(invalid.headers()[CONTENT_RANGE], "bytes */10");

        let malformed = handle_test(request(path, Some("bytes=0-abc")), &allow);
        assert_eq!(malformed.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(malformed.headers()[CONTENT_RANGE], "bytes */10");

        std::fs::File::create(path)
            .unwrap()
            .set_len(MAX_FULL + 1)
            .unwrap();
        assert_eq!(
            handle_test(request(path, None), &allow).status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
    }

    #[test]
    fn handle_edge_cases_missing_param_unsupported_ext_and_empty_range() {
        let allow = AllowList::new();

        // 缺少 p 参数 → 404
        let no_param = HttpRequest::builder()
            .uri(format!("{URL_PREFIX}media"))
            .body(Vec::new())
            .unwrap();
        assert_eq!(
            handle_test(no_param, &allow).status(),
            StatusCode::NOT_FOUND
        );

        // 白名单内但不支持的扩展名 → 404
        let txt = crate::test_support::TempPath::file("preview_txt", "txt");
        std::fs::write(&txt, b"hello").unwrap();
        allow.insert(txt.path());
        assert_eq!(
            handle_test(request(txt.path(), None), &allow).status(),
            StatusCode::NOT_FOUND
        );

        // 0 字节视频带 Range → 416 + bytes */0
        let empty = crate::test_support::TempPath::file("preview_empty", "webm");
        std::fs::write(&empty, b"").unwrap();
        allow.insert(empty.path());
        let resp = handle_test(request(empty.path(), Some("bytes=0-0")), &allow);
        assert_eq!(resp.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(resp.headers()[CONTENT_RANGE], "bytes */0");
    }

    /// 回归：单次响应封顶在 MAX_WINDOW——开区间与显式大 end 都不得展开成
    /// 整个大文件的一次性分配（GB 级输入 OOM → panic=abort 直接崩进程）。
    #[test]
    fn range_parsing_caps_single_response_window() {
        let gb = 2u64 * 1024 * 1024 * 1024;
        let cap = 8 * 1024 * 1024;
        assert_eq!(parse_range(Some("bytes=0-"), gb), Some((0, cap - 1)));
        assert_eq!(
            parse_range(Some(&format!("bytes=100-{gb}")), gb),
            Some((100, 100 + cap - 1))
        );
        // 窗口不干扰正常小请求
        assert_eq!(parse_range(Some("bytes=0-99"), gb), Some((0, 99)));
    }

    #[test]
    fn mime_by_extension() {
        assert_eq!(mime_for(Path::new("a.webm")), Some("video/webm"));
        assert_eq!(mime_for(Path::new("B.PNG")), Some("image/png"));
        // 回归：apng 曾只在 wasm 表里，桌面协议侧漏了 → 输入预览 404
        assert_eq!(mime_for(Path::new("a.apng")), Some("image/png"));
        assert_eq!(mime_for(Path::new("c.txt")), None);
    }

    #[test]
    fn full_response_serves_image_over_window() {
        // 回归：>8 MiB 的 apng 无 Range 时 413，WebView 输入预览显示破图
        let dir = crate::test_support::TempPath::dir("preview_over");
        let path = dir.path().join("big.apng");
        std::fs::write(&path, vec![0u8; (MAX_WINDOW + 1) as usize]).unwrap();
        let allow = AllowList::new();
        allow.insert(&path);
        let req = HttpRequest::builder()
            .uri(media_url(&path))
            .body(Vec::new())
            .unwrap();
        let resp = handle_test(req, &allow);
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.body().len(), (MAX_WINDOW + 1) as usize);
    }

    #[test]
    fn image_ignores_range_and_serves_full_file() {
        // 回归：<img> 若带 bytes=0- 会被截到 8 MiB 窗口 → 残缺图片
        let dir = crate::test_support::TempPath::dir("img_range");
        let path = dir.path().join("big.png");
        std::fs::write(&path, vec![7u8; (MAX_WINDOW + 1) as usize]).unwrap();
        let allow = AllowList::new();
        allow.insert(&path);
        let req = HttpRequest::builder()
            .uri(media_url(&path))
            .header("range", "bytes=0-")
            .body(Vec::new())
            .unwrap();
        let resp = handle_test(req, &allow);
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.body().len(), (MAX_WINDOW + 1) as usize);
    }

    #[test]
    fn handle_rejects_unallowed_path_with_403() {
        let dir = crate::test_support::TempPath::dir("allow_403");
        let dir = dir.path();
        let allowed = dir.join("allowed.png");
        let secret = dir.join("secret.png");
        std::fs::write(&allowed, b"ok").unwrap();
        std::fs::write(&secret, b"secret").unwrap();

        let allow = AllowList::new();
        allow.insert(&allowed);

        assert_eq!(
            handle_test(request(&secret, None), &allow).status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            handle_test(request(&dir.join("missing.png"), None), &allow).status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            handle_test(request(&dir.join("../secret.png"), None), &allow).status(),
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn allowlist_sync_evicts_removed_paths_and_updates_cache() {
        let dir = crate::test_support::TempPath::dir("allow_sync");
        let dir = dir.path();
        let a = dir.join("a.png");
        let b = dir.join("b.png");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();

        let allow = AllowList::new();
        allow.sync([&a, &b]);
        assert_eq!(allow.0.read().unwrap().resolved_cache.len(), 2);
        assert_eq!(
            handle_test(request(&a, None), &allow).status(),
            StatusCode::OK
        );
        assert_eq!(
            handle_test(request(&b, None), &allow).status(),
            StatusCode::OK
        );

        allow.sync([&b]);
        {
            let guard = allow.0.read().unwrap();
            assert_eq!(guard.resolved_cache.len(), 1);
            assert!(guard.resolved_cache.contains_key(&b));
            assert!(!guard.resolved_cache.contains_key(&a));
        }
        assert_eq!(
            handle_test(request(&a, None), &allow).status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            handle_test(request(&b, None), &allow).status(),
            StatusCode::OK
        );
    }

    #[test]
    fn allowlist_matches_pending_output_path_once_created() {
        let dir = crate::test_support::TempPath::dir("allow_pending");
        let out = dir.path().join("out.webm");

        let allow = AllowList::new();
        allow.sync([&out]);
        std::fs::write(&out, b"webmdata").unwrap();
        let resp = handle_test(request(&out, None), &allow);
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.body().as_ref(), b"webmdata");
    }

    #[test]
    fn media_url_format() {
        let url = media_url(Path::new(r"D:\x\y.png"));
        assert!(url.starts_with(URL_PREFIX));
        let url_cn = media_url(Path::new(r"D:\目 录\a.png"));
        assert!(url_cn.contains("%E7%9B%AE")); // 目
        assert!(url_cn.contains("%20"));
        assert_eq!(
            percent_decode(url_cn.rsplit("?p=").next().unwrap()),
            r"D:\目 录\a.png"
        );
    }

    #[test]
    fn thumb_url_and_video_thumbnail_route() {
        assert!(!thumb_url(Path::new("a.png")).contains("thumb=1"));
        assert!(!thumb_url(Path::new("a.gif")).contains("thumb=1"));
        assert!(thumb_url(Path::new("a.mp4")).ends_with("&thumb=1"));
        assert!(thumb_url(Path::new("a.webm")).ends_with("&thumb=1"));

        let input = crate::test_support::TempPath::file("thumb_in", "mp4");
        std::fs::write(&input, crate::test_support::make_y4m(32, 32, 25, 1)).unwrap();

        let allow = AllowList::new();
        let thumbs = RwLock::new(ThumbCache::new(8));
        let blocked_req = HttpRequest::builder()
            .uri(thumb_url(input.path()))
            .body(Vec::new())
            .unwrap();
        assert_eq!(
            handle_with(blocked_req, &allow, &thumbs).status(),
            StatusCode::FORBIDDEN
        );

        allow.insert(input.path());
        let ok_req = HttpRequest::builder()
            .uri(thumb_url(input.path()))
            .body(Vec::new())
            .unwrap();
        let resp = handle_with(ok_req, &allow, &thumbs);
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()[CONTENT_TYPE], "image/png");
        assert_eq!(&resp.body()[..8], b"\x89PNG\r\n\x1a\n");

        // 删除源文件后二次请求仍须命中缩略图缓存（且不污染全局单例缓存）
        let cached_bytes = resp.body().to_vec();
        std::fs::remove_file(input.path()).unwrap();
        let hit_req = HttpRequest::builder()
            .uri(thumb_url(input.path()))
            .body(Vec::new())
            .unwrap();
        let hit_resp = handle_with(hit_req, &allow, &thumbs);
        assert_eq!(hit_resp.status(), StatusCode::OK);
        assert_eq!(hit_resp.body().as_ref(), cached_bytes.as_slice());
    }

    #[test]
    fn thumb_cache_evicts_oldest_and_retains_allowed_entries() {
        let mut cache = ThumbCache::new(2);
        let a = PathBuf::from("a.mp4");
        let b = PathBuf::from("b.mp4");
        let c = PathBuf::from("c.mp4");

        cache.insert(a.clone(), vec![1]);
        cache.insert(b.clone(), vec![2]);
        // Re-inserting `a` refreshes its recency so `b` becomes the oldest entry.
        cache.insert(a.clone(), vec![10]);
        cache.insert(c.clone(), vec![3]);

        assert_eq!(cache.get(&a), Some(vec![10]));
        assert_eq!(cache.get(&b), None);
        assert_eq!(cache.get(&c), Some(vec![3]));

        cache.retain(|k| k == &c);
        assert_eq!(cache.get(&a), None);
        assert_eq!(cache.get(&c), Some(vec![3]));
    }

    #[test]
    fn handle_emits_nosniff_rejects_directories_and_omits_image_accept_ranges() {
        let root = crate::test_support::TempPath::dir("prev_hdrs");
        let img = root.path().join("pic.png");
        let vid = root.path().join("clip.webm");
        let fake_dir = root.path().join("not_a_file.png");
        std::fs::write(&img, b"\x89PNG\r\n\x1a\n").unwrap();
        std::fs::write(&vid, b"webm").unwrap();
        std::fs::create_dir(&fake_dir).unwrap();

        let allow = AllowList::new();
        allow.insert(&img);
        allow.insert(&vid);
        allow.insert(&fake_dir);

        let img_resp = handle_test(request(&img, None), &allow);
        assert_eq!(img_resp.status(), StatusCode::OK);
        assert_eq!(img_resp.headers()[X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert!(!img_resp.headers().contains_key(ACCEPT_RANGES));

        let vid_resp = handle_test(request(&vid, None), &allow);
        assert_eq!(vid_resp.status(), StatusCode::OK);
        assert_eq!(vid_resp.headers()[X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(vid_resp.headers()[ACCEPT_RANGES], "bytes");

        let dir_resp = handle_test(request(&fake_dir, None), &allow);
        assert_eq!(dir_resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(dir_resp.headers()[X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(
            dir_resp.headers()[CONTENT_TYPE],
            "text/plain; charset=utf-8"
        );
    }
}
