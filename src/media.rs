#[cfg(feature = "desktop")]
use ffmpeg_the_third as ffmpeg;
use std::borrow::Cow;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// 网页端浏览器必须整份驻留输入并创建多份转码副本；64 MiB 单文件、128 MiB
/// 队列总量避免普通多选直接推过 wasm 线性内存上限。
#[cfg(target_arch = "wasm32")]
pub const MAX_WEB_INPUT_BYTES: usize = 64 * 1024 * 1024;
#[cfg(target_arch = "wasm32")]
pub const MAX_WEB_QUEUE_BYTES: usize = 128 * 1024 * 1024;

/// 媒体来源：桌面为文件路径；网页端为前端读入内存的字节 + 文件名。
#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    /// 桌面专属（web 只有字节源）：如实标注，避免 wasm 端把它当成可疑死代码。
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    Path(PathBuf),
    /// 网页端：前端已读入内存的文件字节 + 原始文件名（扩展名判定用）。
    /// 使用 `Arc<[u8]>` 共享只读缓冲，避免探测/转码/预览反复整份拷贝。
    /// 桌面端不构造它，但 desktop 单测（bitrate 链）会用，故不能按平台裁掉。
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    Bytes { data: Arc<[u8]>, name: String },
}

#[derive(Debug, Clone)]
pub struct MediaFile {
    source: Source,
    r#type: Option<MediaType>,
    duration: Option<f64>,
    output: Option<PathBuf>,
}

impl MediaFile {
    /// 桌面构造入口（web 用 `from_bytes`）。
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub fn new(path: &Path) -> Self {
        Self::from_source(Source::Path(path.to_path_buf()))
    }

    /// 网页端：前端读入内存的字节 + 文件名（扩展名判定类型）。
    /// 桌面端不调用，但 desktop 单测用它构造 MediaFile，故不能按平台裁掉。
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub fn from_bytes(data: Vec<u8>, name: String) -> Self {
        Self::from_source(Source::Bytes {
            data: Arc::from(data),
            name,
        })
    }

    fn from_source(source: Source) -> Self {
        // 类型探测查 SUPPORTED 表（大小写不敏感，免掉 lowercased 分配）
        let r#type = Self::ext_of(&source).and_then(type_of_ext);
        Self {
            source,
            r#type,
            duration: None,
            output: None,
        }
    }

    /// 扩展名（小写前调用方处理）：Path 用 extension()，Bytes 用 name 的最后一个点后缀
    /// （无点 → None，与 Path 语义一致）。
    fn ext_of(source: &Source) -> Option<&str> {
        match source {
            Source::Path(p) => p.extension().and_then(|e| e.to_str()),
            Source::Bytes { name, .. } => name.rsplit_once('.').map(|(_, ext)| ext),
        }
    }

    /// 桌面专属：文件路径。Bytes 源返回 None（网页端无文件系统路径）。
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub fn path(&self) -> Option<&Path> {
        match &self.source {
            Source::Path(p) => Some(p.as_path()),
            Source::Bytes { .. } => None,
        }
    }

    /// webm 视频的显式解码器名（其它类型与无法读取的头部均为 None，走默认解码）。
    pub fn webm_decoder(&self) -> Option<&'static str> {
        if !matches!(self.r#type, Some(MediaType::Video(VideoType::Webm))) {
            return None;
        }
        let head: Cow<[u8]> = match &self.source {
            Source::Bytes { data, .. } => Cow::Borrowed(&data[..data.len().min(WEBM_HEAD_BYTES)]),
            Source::Path(p) => {
                let mut buf = Vec::new();
                std::fs::File::open(p)
                    .and_then(|f| f.take(WEBM_HEAD_BYTES as u64).read_to_end(&mut buf))
                    .ok()?;
                Cow::Owned(buf)
            }
        };
        WebmCodec::sniff(&head).decoder()
    }

    /// 展示名：Path 用完整路径，Bytes 用原始文件名。
    pub fn display_name(&self) -> String {
        match &self.source {
            Source::Path(p) => p.to_string_lossy().into_owned(),
            Source::Bytes { name, .. } => name.clone(),
        }
    }

    /// 输入文件名主干（不含扩展名）；取不到或为空返回 None。
    /// 产物命名（"保留输入文件名"设置）用。
    pub fn file_stem(&self) -> Option<String> {
        let stem = match &self.source {
            Source::Path(p) => p.file_stem().map(|s| s.to_string_lossy().into_owned()),
            Source::Bytes { name, .. } => name.rsplit_once('.').map(|(stem, _)| stem.to_string()),
        };
        stem.filter(|s| !s.is_empty())
    }

    /// 是否为内存字节源（网页端任务）。
    pub fn is_bytes(&self) -> bool {
        matches!(self.source, Source::Bytes { .. })
    }

    pub fn r#type(&self) -> Option<MediaType> {
        self.r#type.clone()
    }

    pub fn duration(&self) -> Option<f64> {
        self.duration
    }

    /// Bytes 源的共享只读切片句柄（O(1) 引用计数克隆，避免探针/转码/预览整份拷贝）。
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub fn bytes_arc(&self) -> Option<Arc<[u8]>> {
        match &self.source {
            Source::Bytes { data, .. } => Some(Arc::clone(data)),
            Source::Path(_) => None,
        }
    }

    /// Bytes 源输入长度（桌面 metadata 等价物）；Path 源 None。
    pub fn input_len(&self) -> Option<u64> {
        match &self.source {
            Source::Bytes { data, .. } => Some(data.len() as u64),
            Source::Path(p) => std::fs::metadata(p).ok().map(|m| m.len()),
        }
    }

    /// 回填探测时长（网页端由 JS 元数据填充；桌面 probe_desktop 自动填）。
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub fn set_duration(&mut self, duration: f64) {
        if duration.is_finite() && duration > 0.0 {
            self.duration = Some(duration);
        }
    }

    /// 回填探测类型（网页端 APNG 检测：扩展名 png 但 ImageDecoder 报多帧）。
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub fn set_type(&mut self, media_type: MediaType) {
        self.r#type = Some(media_type);
    }

    pub fn output(&self) -> Option<&PathBuf> {
        self.output.as_ref()
    }

    pub fn set_output(&mut self, output: PathBuf) {
        self.output = Some(output);
    }

    pub fn clear_output(&mut self) {
        self.output = None;
    }

    /// 用 ffmpeg 探测真实编码与时长，并纠正按扩展名误判的类型
    /// （如视频容器装着图片编码）。供后台探测线程调用。
    ///
    /// 错误统一成 `String`：两个平台各自的错误类型（`ffmpeg::Error` / 无错误）
    /// 的消费者都只是把它转成 UI 文案，原先的 cfg 双签名只在 app.rs 换来两组
    /// 一模一样语义的 map_err。Bytes 源（网页端）跳过 ffmpeg 探测：时长/类型
    /// 由前端传入，直接 Ok。
    pub fn probe(&mut self) -> Result<(), String> {
        #[cfg(feature = "desktop")]
        {
            if matches!(self.source, Source::Bytes { .. }) {
                return Ok(());
            }
            self.probe_desktop().map_err(|e| e.to_string())
        }
        #[cfg(not(feature = "desktop"))]
        {
            // wasm：无 ffmpeg。Bytes 源类型由前端判定（from_bytes），时长由
            // 前端元数据填充（app.rs 的 native_probe 回填）。
            Ok(())
        }
    }

    #[cfg(feature = "desktop")]
    fn probe_desktop(&mut self) -> Result<(), ffmpeg::Error> {
        let path = self.path().expect("probe on Bytes guarded above");
        let mut ictx = ffmpeg::format::input(path)?;

        let duration = ictx.duration() as f64 / f64::from(ffmpeg::ffi::AV_TIME_BASE);

        let format_name = ictx.format().name().to_string();
        let ist = ictx
            .streams()
            .best(ffmpeg::media::Type::Video)
            .ok_or(ffmpeg::Error::StreamNotFound)?;
        let video_stream_index = ist.index();
        let id = ist.parameters().id();
        let nb_frames = ist.frames();

        match id {
            ffmpeg::codec::id::Id::PNG
            | ffmpeg::codec::id::Id::MJPEG
            | ffmpeg::codec::id::Id::WEBP => {
                match self.r#type().ok_or(ffmpeg::Error::InvalidData)? {
                    MediaType::Image(_) => {}
                    MediaType::Video(_)
                        if is_static_image_stream(&format_name, nb_frames, duration) =>
                    {
                        log::warn!(
                            "{} is a video file, but it contains a static image codec ({format_name})",
                            self.display_name()
                        );
                        self.r#type = Some(match id {
                            ffmpeg::codec::id::Id::PNG => MediaType::Image(ImageType::Png),
                            ffmpeg::codec::id::Id::MJPEG => MediaType::Image(ImageType::Jpg),
                            ffmpeg::codec::id::Id::WEBP => MediaType::Image(ImageType::Webp),
                            _ => unreachable!(),
                        });
                    }
                    MediaType::Video(_) => {}
                }
            }
            _ => match self.r#type().ok_or(ffmpeg::Error::InvalidData)? {
                MediaType::Image(_) => {
                    log::warn!(
                        "{} is an image file, but it contains a video codec",
                        self.display_name()
                    );
                    self.r#type = Some(match id {
                        ffmpeg::codec::id::Id::GIF => MediaType::Video(VideoType::Gif),
                        ffmpeg::codec::id::Id::APNG => MediaType::Video(VideoType::Apng),
                        ffmpeg::codec::id::Id::WEBP_ANIM => {
                            MediaType::Video(VideoType::AnimatedWebP)
                        }
                        ffmpeg::codec::id::Id::VP8 | ffmpeg::codec::id::Id::VP9 => {
                            MediaType::Video(VideoType::Webm)
                        }
                        _ => MediaType::Video(VideoType::Mp4),
                    });
                }
                MediaType::Video(_) => {
                    // 纠正错扩展名的动图容器（如把 GIF/APNG/动画 WebP 改名成 .mp4/.webm）
                    let corrected = match id {
                        ffmpeg::codec::id::Id::GIF => Some(VideoType::Gif),
                        ffmpeg::codec::id::Id::APNG => Some(VideoType::Apng),
                        ffmpeg::codec::id::Id::WEBP_ANIM => Some(VideoType::AnimatedWebP),
                        _ => None,
                    };
                    if let Some(v_type) = corrected {
                        self.r#type = Some(MediaType::Video(v_type));
                    }
                }
            },
        };
        if duration.is_finite() && duration > 0f64 {
            self.duration = Some(duration);
        } else if matches!(self.r#type, Some(MediaType::Video(_))) {
            // 容器无 duration（流式 webm、gif、apng、动画 webp）：按视频流 packet span/累加推算。
            let packet_iter = ictx
                .packets()
                .flatten()
                .filter(|(s, _)| s.index() == video_stream_index)
                .map(|(s, p)| {
                    let tb = f64::from(s.time_base());
                    if !tb.is_finite() || tb <= 0.0 {
                        return (None, 0.0);
                    }
                    let pts = p.pts().map(|v| v as f64 * tb);
                    let dur = (p.duration().max(0) as f64) * tb;
                    (pts, dur)
                });
            if let Some(est) = estimate_packet_duration(packet_iter) {
                self.duration = Some(est);
            }
        }
        Ok(())
    }
}

/// 判断 `PNG` / `MJPEG` / `WEBP` 编码的视频流是否实为改错扩展名的静态图：
/// 仅当解封装器为静态图解封装器（`image2` / `*_pipe`）且非多帧流时判为静态图；
/// 正常 `.mp4` / `.webm` 容器里的 MJPEG（相机）或 PNG（录屏）视频保持视频类型。
#[cfg(any(test, feature = "desktop"))]
fn is_static_image_stream(format_name: &str, nb_frames: i64, duration_sec: f64) -> bool {
    let is_image_demuxer = format_name
        .split(',')
        .any(|n| n == "image2" || n.ends_with("_pipe"));
    if is_image_demuxer {
        return nb_frames <= 1;
    }
    if format_name.split(',').any(|n| n == "mjpeg") {
        return nb_frames <= 1 && (!duration_sec.is_finite() || duration_sec <= 0.0);
    }
    false
}

/// 从数据包 `(pts_sec, dur_sec)` 序列推算媒体时长：优先跨度 `max_end - min_pts`
/// （消除非零 `start_time` 偏移，且兼容全负 PTS 流），缺 `pts` 时回退包时长累加。
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
fn estimate_packet_duration(packets: impl Iterator<Item = (Option<f64>, f64)>) -> Option<f64> {
    let mut min_pts: Option<f64> = None;
    let mut max_end: Option<f64> = None;
    let mut sum_dur = 0.0f64;
    for (pts, dur) in packets {
        let dur = if dur.is_finite() { dur.max(0.0) } else { 0.0 };
        sum_dur += dur;
        if let Some(p) = pts.filter(|v| v.is_finite()) {
            min_pts = Some(min_pts.map_or(p, |m| m.min(p)));
            let end = p + dur;
            if end.is_finite() {
                max_end = Some(max_end.map_or(end, |m| m.max(end)));
            }
        }
    }
    let span = min_pts
        .zip(max_end)
        .map(|(m, e)| (e - m).max(0.0))
        .filter(|s| s.is_finite() && *s > 0.0);
    span.or_else(|| (sum_dur.is_finite() && sum_dur > 0.0).then_some(sum_dur))
}

#[derive(Debug, PartialEq, Clone)]
pub enum MediaType {
    Video(VideoType),
    Image(ImageType),
}

#[derive(Debug, PartialEq, Clone)]
pub enum VideoType {
    Mp4,
    Gif,
    Apng,
    /// webm 输入（VP9 + alpha）：与 gif/apng 同走透明通道，网页恒走 ffmpeg-wasm。
    Webm,
    /// 动画 webp（仅桌面：probe 把扩展名阶段的 Image(Webp) 纠正至此；
    /// 网页端无 probe 纠正路径，恒 Image(Webp) 输出首帧 PNG）。
    /// wasm 侧只有 `for_web` 的兜底 match 臂引用它。
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    AnimatedWebP,
}

impl VideoType {
    /// 输出像素格式：三引擎（sidecar CLI / inprocess libav / web glue）唯一出处。
    /// `yuv420p10` 是 CLI 与 wasm 端都接受的写法（`descriptor().name()` 会给
    /// `yuv420p10le`，改名会连带改 JS 胶水）。
    pub fn pix_fmt(&self) -> &'static str {
        match self {
            VideoType::Mp4 => "yuv420p10",
            VideoType::Gif | VideoType::Apng | VideoType::Webm | VideoType::AnimatedWebP => {
                "yuva420p"
            }
        }
    }
}

/// webm 视频的编解码器：决定显式解码器。原生 vp9 解码器不输出 WebM alpha
/// （BlockAdditions），libvpx-vp9 能输出；VP8 用 libvpx；其余（AV1 等）走默认。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebmCodec {
    Vp8,
    Vp9,
    Other,
}

/// 只看头部：Tracks 必在首个 Cluster 之前（与 duration 补丁同一边界），
/// 元数据远小于 64 KiB。
const WEBM_HEAD_BYTES: usize = 64 * 1024;
impl WebmCodec {
    /// 扫描 Tracks 里的 CodecID 元素（ID 0x86 + 长度 vint 0x85 + 串 `V_VP9`/`V_VP8`）。
    /// 不能按 Cluster ID 截断：SeekHead 的 SeekID 也含 `1F 43 B6 75`（AKAUDON 样本
    /// 偏移 87，Tracks 在 231），截断后 VP9 被判为 Other → 退回原生解码 → alpha 丢失。
    pub fn sniff(head: &[u8]) -> Self {
        let has = |codec: &[u8]| {
            let mut pat = vec![0x86, 0x85];
            pat.extend_from_slice(codec);
            head.windows(pat.len()).any(|w| w == pat.as_slice())
        };
        if has(b"V_VP9") {
            WebmCodec::Vp9
        } else if has(b"V_VP8") {
            WebmCodec::Vp8
        } else {
            WebmCodec::Other
        }
    }

    /// 显式解码器名（sidecar `-c:v` / inprocess `find_by_name` / web glue 共用）；None = 默认。
    pub fn decoder(self) -> Option<&'static str> {
        match self {
            WebmCodec::Vp9 => Some("libvpx-vp9"),
            WebmCodec::Vp8 => Some("libvpx"),
            WebmCodec::Other => None,
        }
    }
}

#[derive(Debug, PartialEq, Clone)]
pub enum ImageType {
    Jpg,
    Png,
    Webp,
}

/// 扩展名 → MIME 的唯一事实源（preview:// 协议白名单、预览输出 data URL、
/// web 输入 Blob URL 三处共用——原先两张手抄表靠注释互相同步，且桌面表
/// 漏了 apng：`.apng` 输入走 preview:// 协议会 404）。None = 不认识（协议
/// 侧据此 404，预览侧各自兜底）。
pub fn mime_for_ext(ext: &str) -> Option<&'static str> {
    match ext {
        "png" | "apng" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "mp4" => Some("video/mp4"),
        "webm" => Some("video/webm"),
        _ => None,
    }
}

/// 扩展名 → 媒体类型的唯一事实源：入队过滤（app）、类型探测（MediaFile）、
/// 文件对话框 accept（toolbar / rfd）、空态文案（task_list）全部从这一张表
/// 派生——原先 app.rs 字符串表与 from_source match 两份靠测试互查。
pub const SUPPORTED: [(&str, MediaType); 8] = [
    ("mp4", MediaType::Video(VideoType::Mp4)),
    ("gif", MediaType::Video(VideoType::Gif)),
    ("apng", MediaType::Video(VideoType::Apng)),
    ("webm", MediaType::Video(VideoType::Webm)),
    ("jpg", MediaType::Image(ImageType::Jpg)),
    ("jpeg", MediaType::Image(ImageType::Jpg)),
    ("png", MediaType::Image(ImageType::Png)),
    ("webp", MediaType::Image(ImageType::Webp)),
];

/// 扩展名（任意大小写）→ 媒体类型；表外 → None。
pub fn type_of_ext(ext: &str) -> Option<MediaType> {
    SUPPORTED
        .iter()
        .find(|(e, _)| e.eq_ignore_ascii_case(ext))
        .map(|(_, t)| t.clone())
}

/// 是否受支持的输入扩展名（入队过滤用）。
pub fn is_supported(ext: &str) -> bool {
    type_of_ext(ext).is_some()
}

/// 纯扩展名迭代（空态文案等展示场景）。
pub fn exts() -> impl Iterator<Item = &'static str> {
    SUPPORTED.iter().map(|(ext, _)| *ext)
}

/// 文件选择器 `.ext` 列表：toolbar 的 accept 属性与 rfd 对话框共用一份拼装。
pub fn dotted_exts() -> Vec<String> {
    exts().map(|ext| format!(".{ext}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 表驱动探测保证：`SUPPORTED` 每项都精确匹配预期 `MediaType`（且大小写不敏感）；
    /// `webp` 在扩展名阶段恒为静态图（动画 webp 由桌面 probe 纠正为 `AnimatedWebP`）；
    /// 无扩展名与未支持扩展名被拒绝。
    #[test]
    fn supported_extensions_are_consistent() {
        for (ext, expected) in SUPPORTED {
            let lower = MediaFile::new(Path::new(&format!("file.{ext}")));
            assert_eq!(
                lower.r#type.as_ref(),
                Some(&expected),
                "SUPPORTED extension '{ext}' mismatch"
            );
            let upper = MediaFile::new(Path::new(&format!("file.{}", ext.to_ascii_uppercase())));
            assert_eq!(
                upper.r#type.as_ref(),
                Some(&expected),
                "uppercase extension '.{}' mismatch",
                ext.to_ascii_uppercase()
            );
        }
        assert_eq!(
            MediaFile::new(Path::new("x.webp")).r#type,
            Some(MediaType::Image(ImageType::Webp))
        );
        assert_eq!(MediaFile::new(Path::new("test")).r#type, None);
        for ext in ["bmp", "txt"] {
            assert_eq!(
                MediaFile::new(Path::new(&format!("file.{ext}"))).r#type,
                None,
                "'{ext}' should be rejected"
            );
        }
    }

    #[test]
    fn from_bytes_type_detection() {
        let mp4 = MediaFile::from_bytes(vec![], "clip.mp4".into());
        assert_eq!(mp4.r#type, Some(MediaType::Video(VideoType::Mp4)));
        let webm = MediaFile::from_bytes(vec![], "clip.webm".into());
        assert_eq!(webm.r#type, Some(MediaType::Video(VideoType::Webm)));
        let gif = MediaFile::from_bytes(vec![], "anim.gif".into());
        assert_eq!(gif.r#type, Some(MediaType::Video(VideoType::Gif)));
        let png = MediaFile::from_bytes(vec![], "pic.png".into());
        assert_eq!(png.r#type, Some(MediaType::Image(ImageType::Png)));
        let unknown = MediaFile::from_bytes(vec![], "file.xyz".into());
        assert_eq!(unknown.r#type, None);
    }

    /// CodecID 元素才算：裸串（无 `86 85` 前缀）不算；SeekHead 里的 Cluster ID 不截断扫描。
    #[test]
    fn webm_codec_sniff_matches_codec_id_element() {
        let tracks = |codec: &[u8]| {
            let mut v = vec![0x16, 0x54, 0xAE, 0x6B, 0x86, 0x85];
            v.extend_from_slice(codec);
            v
        };
        assert_eq!(WebmCodec::sniff(&tracks(b"V_VP9")), WebmCodec::Vp9);
        assert_eq!(WebmCodec::sniff(&tracks(b"V_VP8")), WebmCodec::Vp8);
        assert_eq!(WebmCodec::sniff(&tracks(b"V_AV1")), WebmCodec::Other);
        // SeekHead 的 SeekID 含 Cluster ID，后面的 Tracks 仍须被识别
        let mut seek_then_tracks = vec![0x53, 0xAB, 0x84, 0x1F, 0x43, 0xB6, 0x75];
        seek_then_tracks.extend(tracks(b"V_VP9"));
        assert_eq!(WebmCodec::sniff(&seek_then_tracks), WebmCodec::Vp9);
        let bare = b"xx V_VP9 xx".to_vec();
        assert_eq!(WebmCodec::sniff(&bare), WebmCodec::Other);
        assert_eq!(WebmCodec::Vp9.decoder(), Some("libvpx-vp9"));
        assert_eq!(WebmCodec::Vp8.decoder(), Some("libvpx"));
        assert_eq!(WebmCodec::Other.decoder(), None);
    }

    /// `webm_decoder` 只对 webm 视频给显式解码器；其它容器保持默认（None）。
    #[test]
    fn webm_decoder_routes_only_webm() {
        let vp9 = MediaFile::from_bytes(
            [0x16, 0x54, 0xAE, 0x6B, 0x86, 0x85]
                .iter()
                .copied()
                .chain(*b"V_VP9")
                .collect(),
            "a.webm".into(),
        );
        assert_eq!(vp9.webm_decoder(), Some("libvpx-vp9"));
        let gif = MediaFile::from_bytes(b"V_VP9".to_vec(), "a.gif".into());
        assert_eq!(gif.webm_decoder(), None);
    }

    /// Bytes 契约：probe 直接 Ok（时长/类型由前端传入），path() 为 None。
    #[test]
    fn bytes_source_probe_ok_and_path_none() {
        let mut media = MediaFile::from_bytes(vec![], "a.gif".into());
        assert!(media.path().is_none());
        assert_eq!(media.display_name(), "a.gif");
        media.probe().unwrap();
    }

    #[test]
    fn path_source_still_works() {
        let mut media = MediaFile::new(Path::new("test.mp4"));
        assert!(media.path().is_some());
        assert_eq!(media.display_name(), "test.mp4");
        media.set_output(PathBuf::from("out.webm"));
        assert!(media.output().is_some());
        media.clear_output();
        assert!(media.output().is_none());
    }

    #[test]
    fn estimate_packet_duration_handles_offsets_and_missing_pts() {
        let normal = estimate_packet_duration([(Some(0.0), 0.5), (Some(0.5), 0.5)].into_iter());
        assert!((normal.unwrap() - 1.0).abs() < 1e-9);

        // 非零 start_time 不应被算进时长
        let offset = estimate_packet_duration([(Some(10.0), 0.5), (Some(10.5), 0.5)].into_iter());
        assert!((offset.unwrap() - 1.0).abs() < 1e-9);

        // 缺 pts 时累加包时长
        let no_pts = estimate_packet_duration([(None, 0.1), (None, 0.25)].into_iter());
        assert!((no_pts.unwrap() - 0.35).abs() < 1e-9);

        // 全负 PTS 不应被 0.0 上界拉长跨度
        let neg_pts =
            estimate_packet_duration([(Some(-5.0), 0.25), (Some(-4.75), 0.25)].into_iter());
        assert!((neg_pts.unwrap() - 0.5).abs() < 1e-9);

        // 非有限值应被忽略而非污染结果
        let non_finite = estimate_packet_duration(
            [(Some(f64::INFINITY), f64::NAN), (Some(1.0), 0.5)].into_iter(),
        );
        assert!((non_finite.unwrap() - 0.5).abs() < 1e-9);

        assert_eq!(estimate_packet_duration(std::iter::empty()), None);

        // set_duration 拒绝 Infinity / NaN / 非正值
        let mut media = MediaFile::from_bytes(vec![], "a.mp4".into());
        media.set_duration(f64::INFINITY);
        media.set_duration(f64::NAN);
        media.set_duration(-1.0);
        assert_eq!(media.duration(), None);
    }

    #[test]
    fn from_bytes_shares_arc_buffer_on_clone() {
        let a = MediaFile::from_bytes(vec![1, 2, 3, 4], "clip.mp4".into());
        let b = a.clone();
        let buf_a = a.bytes_arc().unwrap();
        let buf_b = b.bytes_arc().unwrap();
        assert!(Arc::ptr_eq(&buf_a, &buf_b));
        assert_eq!(buf_a.as_ref(), &[1, 2, 3, 4]);
    }

    #[test]
    fn static_image_stream_preserves_mjpeg_and_png_mp4_videos() {
        assert!(!is_static_image_stream("mov,mp4,m4a,3gp,3g2,mj2", 120, 4.0));
        assert!(!is_static_image_stream("matroska,webm", 0, 2.0));
        assert!(is_static_image_stream("image2", 1, 0.04));
        assert!(is_static_image_stream("png_pipe", 0, 0.0));
        assert!(is_static_image_stream("jpeg_pipe", 1, 0.0));
        assert!(!is_static_image_stream("mjpeg", 30, 1.0));
    }
}
