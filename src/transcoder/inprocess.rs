//! 进程内转码（E6 第一阶段）：libav API 解码→滤镜→编码→封装。
//!
//! 与 sidecar 路径（`mod.rs::run_with_progress`）行为对齐：
//! - 码率/系数/CRF/bufsize 语义与 `gen_command` 逐字一致（共享
//!   `effective_duration` / `resolve_factor`）
//! - 滤镜规格与 CLI 字符串逐字一致（含 `flags=lanczos`）
//! - webm 时长补丁对两种路径同样生效（`run_video`）
//! - 取消经 `cancel_flag`：无需 kill 进程，Drop 链自动释放
//!
//! 时间基决策：整条管道统一 1/1000（毫秒）。解码后帧 pts 一次性重缩放到
//! 1/1000，编码器/输出流/滤镜 buffer 参数均以此为基准，mux 前无需再缩放。

use super::command::{BUFSIZE_RATIO, VP9_CRF, scale_filter};
use super::{TranscodeError, Transcoder};
use crate::media::{MediaType, VideoType};
use ffmpeg_the_third as ffmpeg;
use ffmpeg_the_third::Rational;
use ffmpeg_the_third::codec::threading;
use ffmpeg_the_third::format::Pixel;
use ffmpeg_the_third::frame::video::Video as VideoFrame;
use ffmpeg_the_third::util::mathematics::Rescale;
use std::sync::LazyLock;
use std::sync::atomic::Ordering;

/// POSIX EAGAIN（Windows MSVC CRT errno.h / Linux 均为 11；macOS / BSD 为 35，
/// 11 在 Darwin 上是 EDEADLK）。不使用 `std::io::Error::from_raw_os_error`：
/// 在 Windows 上它按 Win32 错误码而非 CRT errno 解释（11 = ERROR_BAD_FORMAT）。
/// 语义：`Error::Other { errno }` 持正向 errno（ffmpeg-the-third 的 From 已归一）。
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
const EAGAIN: i32 = 35;
#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
)))]
const EAGAIN: i32 = 11;

/// 输出流时间基：webm muxer 惯例毫秒。
const OUT_TB: Rational = Rational(1, 1000);

/// libav 全局初始化（进程一次；失败也只试一次，后续报 Decoder 错误）。
static LIBAV_INIT: LazyLock<()> = LazyLock::new(|| {
    let _ = ffmpeg::init();
});

impl Transcoder {
    /// 进程内转码：解码→滤镜→编码→封装，帧循环内检查 cancel_flag。
    /// on_progress 以帧 pts / 输入时长上报（0..=1）。
    pub fn run_inprocess(
        &mut self,
        mut on_progress: impl FnMut(f32),
    ) -> Result<(), TranscodeError> {
        LazyLock::force(&LIBAV_INIT);
        let media_type = self
            .media_file
            .r#type()
            .ok_or(TranscodeError::InvalidMediaType)?;
        match media_type {
            MediaType::Video(v_type) => {
                self.run_inprocess_video(v_type, &mut on_progress)?;
                // 与 sidecar 路径一致：写盘后打时长补丁（第一阶段两种路径都生效）
                self.run_video()
            }
            MediaType::Image(_) => {
                let raw = self.encode_image_rgba()?;
                self.write_optimized_png(&raw)
            }
        }
    }

    /// 视频管道：解码 → 滤镜 → 编码（首帧开编码器）→ 写包 → drain → trailer。
    fn run_inprocess_video(
        &mut self,
        v_type: VideoType,
        on_progress: &mut impl FnMut(f32),
    ) -> Result<(), TranscodeError> {
        let (duration, target_bitrate) = self.video_bitrate(&v_type)?;
        let out_pix = pixel_of(v_type.pix_fmt());

        let input_path = self
            .media_file
            .path()
            .ok_or(TranscodeError::InvalidOutputPath)?
            .to_path_buf();
        let mut ictx = ffmpeg::format::input(&input_path)?;
        let istream = ictx
            .streams()
            .best(ffmpeg::media::Type::Video)
            .ok_or(TranscodeError::Decoder("no video stream".into()))?;
        let stream_index = istream.index();

        // 输出流的平均帧率：强制 fps 优先，否则沿用源流（matroska 用它推
        // 导 track 默认块时长——缺失时最后一帧时长记 0，流 DURATION 标签
        // 会比 CLI 少一帧的时长）
        let fps = if self.target_fps > 0.0 {
            Some(fps_rational(self.target_fps))
        } else {
            let src_fps = istream.avg_frame_rate();
            (src_fps.numerator() > 0 && src_fps.denominator() > 0).then_some(src_fps)
        };
        // 显式解码器：webm VP9 的 alpha 只有 libvpx-vp9 能解出（见 MediaFile::webm_decoder）。
        // 指定了却不存在 → 报错而非静默回落（回落会丢 alpha 且无提示）。
        let explicit = match self.media_file.webm_decoder() {
            Some(name) => {
                Some(ffmpeg::codec::decoder::find_by_name(name).ok_or_else(|| {
                    TranscodeError::Decoder(format!("decoder {name} not built in"))
                })?)
            }
            None => None,
        };
        let mut dec_ctx = ffmpeg::codec::Context::from_parameters(istream.parameters())?;
        let threads = std::thread::available_parallelism().map_or(2, |n| n.get());
        dec_ctx.set_threading(threading::Config {
            kind: threading::Type::Frame,
            count: threads,
        });
        // `Decoder::video()` 会按 codec id 重新查找（即原生 vp9），必须用 open_as 指定。
        let mut decoder = match explicit {
            Some(codec) => dec_ctx.decoder().open_as(codec)?.video()?,
            None => dec_ctx.decoder().video()?,
        };

        // time_base：未 open 的 decoder 常为 0/1（无效），回退容器流 tb；
        // packet 统一重缩放到该基，解码输出帧 pts 即在此基下。
        let in_tb = {
            let tb = decoder.time_base();
            if tb.numerator() <= 0 || tb.denominator() <= 0 {
                istream.time_base()
            } else {
                tb
            }
        };
        let mut sar = decoder.aspect_ratio();
        if sar.numerator() == 0 {
            sar = Rational(1, 1);
        }
        let stream_orient = stream_orientation(&istream);

        // 编码器（open 推迟到首帧：宽高以滤镜输出为准；setter 都在 Video 包装上）
        let codec = ffmpeg::codec::encoder::find_by_name("libvpx-vp9")
            .ok_or(TranscodeError::EncoderNotFound("libvpx-vp9"))?;
        let enc_ctx = ffmpeg::codec::Context::new_with_codec(codec);
        let mut enc_video_opt = Some(enc_ctx.encoder().video()?);
        // webm muxer 需要全局头（open 时生成 extradata 供 copy_parameters）
        enc_video_opt
            .as_mut()
            .unwrap()
            .set_flags(ffmpeg::codec::Flags::GLOBAL_HEADER);
        enc_video_opt.as_mut().unwrap().set_time_base(OUT_TB);
        enc_video_opt
            .as_mut()
            .unwrap()
            .set_bit_rate(target_bitrate as usize);
        // CLI 语义对齐：ffmpeg.c 的 -b:v 只设 AVCodecContext.bit_rate（libvpx 的
        // rc_target_bitrate），rc_max_rate 保持 0（VBR）；-bufsize → rc_buffer_size。
        // 之前多设 rc_max_rate=b:v 迫使 libvpx 进入 CBR 式封顶，输出比 CLI 小 ~35%。
        let mut opts = Some(ffmpeg::Dictionary::new());
        opts.as_mut().unwrap().set("crf", VP9_CRF.to_string());
        opts.as_mut().unwrap().set("row-mt", "1");
        opts.as_mut().unwrap().set(
            "rc_buffer_size",
            (target_bitrate as f64 * BUFSIZE_RATIO).to_string(),
        );

        let out_path = self
            .get_output()
            .ok_or(TranscodeError::OutputNotSet)?
            .clone();
        let mut octx = ffmpeg::format::output_as(&out_path, "webm")
            .map_err(|e| TranscodeError::Muxer(e.to_string()))?;

        let mut packet = ffmpeg::Packet::empty();
        let mut iframe = VideoFrame::empty();
        let mut oframe = VideoFrame::empty();
        let mut last_pts: Option<i64> = None;
        let mut decoded_frames = 0u64;
        let mut enc: Option<ffmpeg::codec::encoder::video::Encoder> = None;
        let mut graph_state: Option<(ffmpeg::filter::Graph, Rational, Orientation)> = None;
        let (target_w, target_h, target_fps) =
            (self.target_width, self.target_height, self.target_fps);
        let fallback_dims = (decoder.width(), decoder.height(), decoder.format());

        // 收编码器包并写盘（enc 已 open）
        macro_rules! write_packets {
            ($enc:expr) => {
                loop {
                    match $enc.receive_packet(&mut packet) {
                        Ok(()) => {
                            packet.set_stream(0);
                            packet
                                .write_interleaved(&mut octx)
                                .map_err(|e| TranscodeError::Muxer(e.to_string()))?;
                        }
                        // VP9 delay：EOF 即收尾；EAGAIN 表示暂无包
                        Err(ffmpeg::Error::Eof) => break,
                        Err(ffmpeg::Error::Other { errno }) if errno == EAGAIN => break,
                        Err(e) => return Err(TranscodeError::Encoder(e.to_string())),
                    }
                }
            };
        }

        // 拉滤镜输出直到 EAGAIN/Eof，逐帧送编码器（首帧处 open + write_header）
        macro_rules! drain_filter {
            () => {{
                let (graph, filter_out_tb, orient) = graph_state.as_mut().unwrap();
                loop {
                    if self.cancel_flag.load(Ordering::Relaxed) {
                        return Err(TranscodeError::Cancelled);
                    }
                    match sink_frame(graph, &mut oframe) {
                        Ok(()) => {
                            let oriented = if orient.is_identity() {
                                None
                            } else {
                                Some(transform_video_frame(&oframe, *orient))
                            };
                            let frame_ref = oriented.as_ref().unwrap_or(&oframe);
                            if enc.is_none() {
                                let mut enc_video = enc_video_opt.take().unwrap();
                                enc_video.set_width(frame_ref.width());
                                enc_video.set_height(frame_ref.height());
                                enc_video.set_format(out_pix);
                                if let Some(fps) = fps {
                                    enc_video.set_frame_rate(Some(fps));
                                }
                                let opened = enc_video
                                    .open_with(opts.take().unwrap())
                                    .map_err(map_open_err)?;
                                // opened: video::Encoder(pub Video(pub Context))；先导出参数
                                let params = ffmpeg::codec::Parameters::from(&opened);
                                let mut ost = octx
                                    .add_stream(codec)
                                    .map_err(|e| TranscodeError::Muxer(e.to_string()))?;
                                ost.set_time_base(OUT_TB);
                                if let Some(fps) = fps {
                                    ost.set_avg_frame_rate(fps);
                                }
                                ost.set_parameters(params);
                                octx.write_header()
                                    .map_err(|e| TranscodeError::Muxer(e.to_string()))?;
                                enc = Some(opened);
                            }
                            // VFR/异常源可能出现 pts=None 或非单调的帧；libvpx
                            // 拿到 NOPTS/回退时间戳会产生损坏输出。统一走
                            // next_pts：重缩放并钳位为 last+1ms，保证严格递增。
                            let pts = next_pts(last_pts, oframe.pts(), *filter_out_tb, OUT_TB);
                            last_pts = Some(pts);
                            let send_owned;
                            let send_ref = if let Some(mut f) = oriented {
                                f.set_pts(Some(pts));
                                f.set_kind(ffmpeg::util::picture::Type::None);
                                send_owned = f;
                                &send_owned
                            } else {
                                oframe.set_pts(Some(pts));
                                // 解码器（apng/png）把每帧标成 I 帧，libvpx 见 I 即强制关键帧，
                                // 整段全 K 帧 → 体积膨胀约 18×。CLI 在编码前同样清为 NONE。
                                oframe.set_kind(ffmpeg::util::picture::Type::None);
                                &oframe
                            };
                            if duration > 0.0 {
                                let seconds = pts as f64 * OUT_TB.numerator() as f64
                                    / OUT_TB.denominator() as f64;
                                on_progress((seconds / duration).clamp(0.0, 1.0) as f32);
                            }
                            let encoder = enc.as_mut().unwrap();
                            encoder
                                .send_frame(send_ref)
                                .map_err(|e| TranscodeError::Encoder(e.to_string()))?;
                            write_packets!(encoder);
                        }
                        Err(ffmpeg::Error::Eof) => break,
                        Err(ffmpeg::Error::Other { errno }) if errno == EAGAIN => break,
                        Err(e) => return Err(TranscodeError::Filter(e.to_string())),
                    }
                }
            }};
        }

        macro_rules! push_decoded {
            () => {{
                if graph_state.is_none() {
                    let orient = frame_orientation(&iframe)
                        .or(stream_orient)
                        .unwrap_or(Orientation::IDENTITY);
                    let (sw, sh) = if orient.swaps_axes {
                        (target_h, target_w)
                    } else {
                        (target_w, target_h)
                    };
                    let scale = scale_filter(sw, sh);
                    let spec = video_filter_spec(scale.as_deref(), target_fps);
                    let in_w = if iframe.width() > 0 {
                        iframe.width()
                    } else {
                        fallback_dims.0
                    };
                    let in_h = if iframe.height() > 0 {
                        iframe.height()
                    } else {
                        fallback_dims.1
                    };
                    let in_pix = if iframe.format() != Pixel::None {
                        iframe.format()
                    } else {
                        fallback_dims.2
                    };
                    let mut graph =
                        build_graph(in_w, in_h, in_pix, in_tb, sar, out_pix, spec.as_deref())?;
                    let filter_out_tb = sink_time_base(&mut graph, in_tb);
                    graph_state = Some((graph, filter_out_tb, orient));
                }
                let (graph, _, _) = graph_state.as_mut().unwrap();
                push_frame(graph, &iframe).map_err(|e| TranscodeError::Filter(e.to_string()))?;
                drain_filter!();
            }};
        }

        for res in ictx.packets() {
            let (stream, ipacket) = res.map_err(|e| TranscodeError::Decoder(e.to_string()))?;
            if stream.index() != stream_index {
                continue;
            }
            if self.cancel_flag.load(Ordering::Relaxed) {
                return Err(TranscodeError::Cancelled);
            }
            // packet pts 已在流 tb（in_tb）下，无需重缩放（decoder tb = stream tb）
            decoder
                .send_packet(&ipacket)
                .map_err(|e| TranscodeError::Decoder(e.to_string()))?;
            loop {
                match decoder.receive_frame(&mut iframe) {
                    Ok(()) => {
                        decoded_frames += 1;
                        push_decoded!();
                    }
                    Err(ffmpeg::Error::Eof) => break,
                    Err(ffmpeg::Error::Other { errno }) if errno == EAGAIN => break,
                    Err(e) => return Err(TranscodeError::Decoder(e.to_string())),
                }
            }
        }

        // 解码器 drain → 滤镜 flush → 编码器 EOF flush（VP9 delay 靠 Eof 收尾）
        decoder
            .send_eof()
            .map_err(|e| TranscodeError::Decoder(e.to_string()))?;
        loop {
            match decoder.receive_frame(&mut iframe) {
                Ok(()) => {
                    decoded_frames += 1;
                    push_decoded!();
                }
                Err(ffmpeg::Error::Eof) => break,
                // EAGAIN 在 drain 阶段等于"暂时没帧"：已无输入可喂，continue 会
                // 原地自旋（无 cancel 检查、持锁不放）；与兄弟循环一致按终止处理
                Err(ffmpeg::Error::Other { errno }) if errno == EAGAIN => break,
                Err(e) => return Err(TranscodeError::Decoder(e.to_string())),
            }
        }
        if decoded_frames == 0 {
            return Err(TranscodeError::Decoder("no frame decoded".into()));
        }
        push_flush(&mut graph_state.as_mut().unwrap().0)
            .map_err(|e| TranscodeError::Filter(e.to_string()))?;
        drain_filter!();
        if enc.is_none() {
            return Err(TranscodeError::Decoder("no filtered frame".into()));
        }
        if let Some(encoder) = enc.as_mut() {
            encoder
                .send_eof()
                .map_err(|e| TranscodeError::Encoder(e.to_string()))?;
            write_packets!(encoder);
        }
        octx.write_trailer()
            .map_err(|e| TranscodeError::Muxer(e.to_string()))?;
        Ok(())
    }

    /// 图片管道：解码首帧 → 滤镜(RGBA) → png 编码进内存 → oxipng → 写盘。
    fn encode_image_rgba(&mut self) -> Result<Vec<u8>, TranscodeError> {
        let input_path = self
            .media_file
            .path()
            .ok_or(TranscodeError::InvalidOutputPath)?
            .to_path_buf();
        let mut ictx = ffmpeg::format::input(&input_path)?;
        let istream = ictx
            .streams()
            .best(ffmpeg::media::Type::Video)
            .ok_or(TranscodeError::Decoder("no video stream".into()))?;
        let stream_index = istream.index();
        let mut decoder = ffmpeg::codec::Context::from_parameters(istream.parameters())?
            .decoder()
            .video()?;

        let in_tb = {
            let tb = decoder.time_base();
            if tb.numerator() <= 0 || tb.denominator() <= 0 {
                istream.time_base()
            } else {
                tb
            }
        };
        let mut sar = decoder.aspect_ratio();
        if sar.numerator() == 0 {
            sar = Rational(1, 1);
        }
        let stream_orient = stream_orientation(&istream);

        let mut iframe = VideoFrame::empty();
        let mut oframe = VideoFrame::empty();
        // 先解码首帧再建滤镜图：EXIF / 容器旋转与实际像素格式可能在首帧才确定
        let mut got = false;
        for res in ictx.packets() {
            let (stream, ipacket) = res.map_err(|e| TranscodeError::Decoder(e.to_string()))?;
            if stream.index() != stream_index {
                continue;
            }
            if self.cancel_flag.load(Ordering::Relaxed) {
                return Err(TranscodeError::Cancelled);
            }
            decoder
                .send_packet(&ipacket)
                .map_err(|e| TranscodeError::Decoder(e.to_string()))?;
            match decoder.receive_frame(&mut iframe) {
                Ok(()) => {
                    got = true;
                    break;
                }
                Err(ffmpeg::Error::Eof) => break,
                Err(ffmpeg::Error::Other { errno }) if errno == EAGAIN => {}
                Err(e) => return Err(TranscodeError::Decoder(e.to_string())),
            }
        }
        if !got {
            decoder
                .send_eof()
                .map_err(|e| TranscodeError::Decoder(e.to_string()))?;
            match decoder.receive_frame(&mut iframe) {
                Ok(()) => got = true,
                Err(ffmpeg::Error::Eof) => {}
                Err(ffmpeg::Error::Other { errno }) if errno == EAGAIN => {}
                Err(e) => return Err(TranscodeError::Decoder(e.to_string())),
            }
        }
        if !got {
            return Err(TranscodeError::Decoder("no frame decoded".into()));
        }

        let orient = frame_orientation(&iframe)
            .or(stream_orient)
            .unwrap_or(Orientation::IDENTITY);
        let (sw, sh) = if orient.swaps_axes {
            (self.target_height, self.target_width)
        } else {
            (self.target_width, self.target_height)
        };
        let scale = scale_filter(sw, sh);
        let in_w = if iframe.width() > 0 {
            iframe.width()
        } else {
            decoder.width()
        };
        let in_h = if iframe.height() > 0 {
            iframe.height()
        } else {
            decoder.height()
        };
        let in_pix = if iframe.format() != Pixel::None {
            iframe.format()
        } else {
            decoder.format()
        };
        let mut graph = build_graph(
            in_w,
            in_h,
            in_pix,
            in_tb,
            sar,
            Pixel::RGBA,
            scale.as_deref(),
        )?;
        push_frame(&mut graph, &iframe).map_err(|e| TranscodeError::Filter(e.to_string()))?;

        // 滤镜 flush 后取输出帧（静态图单帧）
        push_flush(&mut graph).map_err(|e| TranscodeError::Filter(e.to_string()))?;
        let mut out_frame = None;
        loop {
            match sink_frame(&mut graph, &mut oframe) {
                Ok(()) => out_frame = Some(oframe.clone()),
                Err(ffmpeg::Error::Eof) => break,
                Err(ffmpeg::Error::Other { errno }) if errno == EAGAIN => break,
                Err(e) => return Err(TranscodeError::Filter(e.to_string())),
            }
        }
        let out_frame = out_frame.ok_or(TranscodeError::Filter("no filtered frame".into()))?;
        let out_frame = if orient.is_identity() {
            out_frame
        } else {
            transform_video_frame(&out_frame, orient)
        };
        // png 编码进内存（PNG 裸流即文件格式，无需 muxer；alpha 对不透明源无害）
        let codec = ffmpeg::codec::encoder::find_by_name("png")
            .ok_or(TranscodeError::EncoderNotFound("png"))?;
        let enc_ctx = ffmpeg::codec::Context::new_with_codec(codec);
        let mut enc = enc_ctx.encoder().video()?;
        enc.set_width(out_frame.width());
        enc.set_height(out_frame.height());
        enc.set_format(Pixel::RGBA);
        enc.set_time_base(OUT_TB);
        let mut encoder = enc
            .open()
            .map_err(|e| TranscodeError::Encoder(e.to_string()))?;
        encoder
            .send_frame(&out_frame)
            .map_err(|e| TranscodeError::Encoder(e.to_string()))?;
        encoder
            .send_eof()
            .map_err(|e| TranscodeError::Encoder(e.to_string()))?;
        let mut pkt = ffmpeg::Packet::empty();
        let mut png = Vec::new();
        loop {
            match encoder.receive_packet(&mut pkt) {
                Ok(()) => {
                    if let Some(data) = pkt.data() {
                        png.extend_from_slice(data);
                    }
                }
                Err(ffmpeg::Error::Eof) => break,
                // 同上：drain 阶段 EAGAIN 不能 continue（原地自旋，无帧可喂）
                Err(ffmpeg::Error::Other { errno }) if errno == EAGAIN => break,
                Err(e) => return Err(TranscodeError::Encoder(e.to_string())),
            }
        }
        Ok(png)
    }

    /// oxipng 内存优化（preset 4）→ 写盘。sidecar `run_image` 同样复用。
    pub(super) fn write_optimized_png(&mut self, raw: &[u8]) -> Result<(), TranscodeError> {
        let mut option = oxipng::Options::from_preset(4);
        option.strip = oxipng::StripChunks::Safe;
        option.optimize_alpha = true;
        let optimized = oxipng::optimize_from_memory(raw, &option)
            .map_err(|_| TranscodeError::ImagePipe("optimize failed"))?;
        self.store_output(optimized)
    }
}

/// 共享 pix_fmt 字符串 → libav 像素格式枚举。`VideoType::pix_fmt` 返回字符串是
/// 因为 CLI 与浏览器 glue 都按名字要格式；这里把它翻译回 libav 的类型。
fn pixel_of(pix_fmt: &str) -> Pixel {
    match pix_fmt {
        "yuv420p10" => Pixel::YUV420P10LE,
        // 其余取值（yuva420p）由 VideoType::pix_fmt 保证
        _ => Pixel::YUVA420P,
    }
}

/// 拼接视频滤镜链（scale + 可选 fps）；两者均无时返回 None（仅做像素格式转换）。
fn video_filter_spec(scale: Option<&str>, target_fps: f64) -> Option<String> {
    match (scale, target_fps > 0.0) {
        (Some(s), true) => Some(format!("{s},fps={target_fps}")),
        (Some(s), false) => Some(s.to_string()),
        (None, true) => Some(format!("fps={target_fps}")),
        (None, false) => None,
    }
}

/// 组装滤镜图：buffer → [spec →] format=<out_pix> → buffersink。
/// 中间滤镜经 Parser 挂接手工 add 的 buffer/buffersink（the-third 惯用法）。
fn build_graph(
    in_w: u32,
    in_h: u32,
    in_pix: Pixel,
    in_tb: Rational,
    in_sar: Rational,
    out_pix: Pixel,
    spec: Option<&str>,
) -> Result<ffmpeg::filter::Graph, TranscodeError> {
    let mut graph = ffmpeg::filter::Graph::new();
    let buffer = ffmpeg::filter::find("buffer")
        .ok_or(TranscodeError::Filter("filter 'buffer' not found".into()))?;
    let in_pix_name = in_pix.descriptor().map_or("none", |d| d.name());
    graph
        .add(
            &buffer,
            "in",
            &format!(
                "video_size={in_w}x{in_h}:pix_fmt={in_pix_name}:time_base={}/{}:pixel_aspect={}/{}",
                in_tb.numerator(),
                in_tb.denominator(),
                in_sar.numerator(),
                in_sar.denominator(),
            ),
        )
        .map_err(|e| TranscodeError::Filter(e.to_string()))?;
    let buffersink = ffmpeg::filter::find("buffersink").ok_or(TranscodeError::Filter(
        "filter 'buffersink' not found".into(),
    ))?;
    graph
        .add(&buffersink, "out", "")
        .map_err(|e| TranscodeError::Filter(e.to_string()))?;
    // buffersink 的 pix_fmts 选项限定输出像素格式
    graph.get("out").unwrap().set_pixel_format(out_pix);
    // spec 挂到 "in" 的输出 pad 与 "out" 的输入 pad 之间；无 spec 时只做格式转换
    let out_pix_name = out_pix.descriptor().map_or("none", |d| d.name());
    let filter_desc = match spec {
        Some(s) => format!("{s},format={out_pix_name}"),
        None => format!("format={out_pix_name}"),
    };
    graph
        .output("in", 0)
        .and_then(|p| p.input("out", 0))
        .and_then(|p| p.parse(&filter_desc))
        .map_err(|e| TranscodeError::Filter(e.to_string()))?;
    graph
        .validate()
        .map_err(|e| TranscodeError::Filter(e.to_string()))?;
    Ok(graph)
}

/// 送一帧进滤镜 source（每次重新 get，借用模型不允许长期持有 Source）。
fn push_frame(graph: &mut ffmpeg::filter::Graph, frame: &VideoFrame) -> Result<(), ffmpeg::Error> {
    graph.get("in").unwrap().source().add(frame)
}

/// 结束滤镜输入（av_buffersrc_add_frame(null)）。
fn push_flush(graph: &mut ffmpeg::filter::Graph) -> Result<(), ffmpeg::Error> {
    graph.get("in").unwrap().source().flush()
}

/// 从滤镜图拉一帧（每次重新 get）。
fn sink_frame(
    graph: &mut ffmpeg::filter::Graph,
    frame: &mut VideoFrame,
) -> Result<(), ffmpeg::Error> {
    graph.get("out").unwrap().sink().frame(frame)
}

/// 取滤镜图输出端（buffersink）的实际时间基：
/// `fps` 滤镜会把输出端时间基改为 `1 / target_fps`，`oframe.pts()` 落在该基下。
fn sink_time_base(graph: &mut ffmpeg::filter::Graph, fallback: Rational) -> Rational {
    let Some(out) = graph.get("out") else {
        return fallback;
    };
    let raw = unsafe { ffmpeg::ffi::av_buffersink_get_time_base(out.as_ptr()) };
    if raw.num > 0 && raw.den > 0 {
        Rational(raw.num, raw.den)
    } else {
        fallback
    }
}

/// 由 display matrix 推导的轴向旋转/镜像方向（仅支持 90° 倍数与翻转）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Orientation {
    swaps_axes: bool,
    flip_x: bool,
    flip_y: bool,
}

impl Orientation {
    const IDENTITY: Self = Self {
        swaps_axes: false,
        flip_x: false,
        flip_y: false,
    };

    fn is_identity(self) -> bool {
        !self.swaps_axes && !self.flip_x && !self.flip_y
    }

    /// 解析 FFmpeg `AV_PKT_DATA_DISPLAYMATRIX` / `AV_FRAME_DATA_DISPLAYMATRIX`（3×3 定点矩阵）。
    /// `p' = a*p + c*q`, `q' = b*p + d*q`。
    fn from_display_matrix(m: &[i32; 9]) -> Self {
        let (a, b, c, d) = (i64::from(m[0]), i64::from(m[1]), i64::from(m[3]), i64::from(m[4]));
        if a.abs() >= b.abs() && d.abs() >= c.abs() && a != 0 && d != 0 {
            Self {
                swaps_axes: false,
                flip_x: a < 0,
                flip_y: d < 0,
            }
        } else if b.abs() > a.abs() && c.abs() > d.abs() && b != 0 && c != 0 {
            Self {
                swaps_axes: true,
                flip_x: c < 0,
                flip_y: b < 0,
            }
        } else {
            Self::IDENTITY
        }
    }

    fn map_point(self, x: usize, y: usize, w: usize, h: usize) -> (usize, usize) {
        if self.swaps_axes {
            let dx = if self.flip_x { h - 1 - y } else { y };
            let dy = if self.flip_y { w - 1 - x } else { x };
            (dx, dy)
        } else {
            let dx = if self.flip_x { w - 1 - x } else { x };
            let dy = if self.flip_y { h - 1 - y } else { y };
            (dx, dy)
        }
    }
}

fn decode_display_matrix(bytes: &[u8]) -> Option<[i32; 9]> {
    if bytes.len() < 36 {
        return None;
    }
    let mut matrix = [0i32; 9];
    let (chunks, _) = bytes.as_chunks::<4>();
    for (slot, chunk) in matrix.iter_mut().zip(chunks) {
        *slot = i32::from_ne_bytes(*chunk);
    }
    Some(matrix)
}

fn stream_orientation(stream: &ffmpeg::Stream) -> Option<Orientation> {
    let params = stream.parameters();
    let raw = unsafe { &*params.as_ptr() };
    let sd = unsafe {
        ffmpeg::ffi::av_packet_side_data_get(
            raw.coded_side_data,
            raw.nb_coded_side_data,
            ffmpeg::ffi::AVPacketSideDataType::DISPLAYMATRIX,
        )
    };
    if sd.is_null() {
        return None;
    }
    let bytes = unsafe {
        let sd_ref = &*sd;
        if sd_ref.data.is_null() || sd_ref.size < 36 {
            return None;
        }
        std::slice::from_raw_parts(sd_ref.data, 36)
    };
    decode_display_matrix(bytes).map(|m| Orientation::from_display_matrix(&m))
}

fn frame_orientation(frame: &VideoFrame) -> Option<Orientation> {
    let sd = frame.side_data(ffmpeg::frame::side_data::Type::DisplayMatrix)?;
    decode_display_matrix(sd.data()).map(|m| Orientation::from_display_matrix(&m))
}

/// 按 `orient` 在纯 Rust 中旋转/翻转各平面像素（静态 libavfilter 未编入 transpose/flip）。
fn transform_video_frame(src: &VideoFrame, orient: Orientation) -> VideoFrame {
    let (dst_w, dst_h) = if orient.swaps_axes {
        (src.height(), src.width())
    } else {
        (src.width(), src.height())
    };
    let mut dst = VideoFrame::new(src.format(), dst_w, dst_h);
    dst.set_pts(src.pts());
    dst.set_color_space(src.color_space());
    dst.set_color_range(src.color_range());
    dst.set_color_primaries(src.color_primaries());
    dst.set_color_transfer_characteristic(src.color_transfer_characteristic());

    let bpp = match src.format() {
        Pixel::RGBA => 4usize,
        Pixel::YUV420P10LE => 2usize,
        _ => 1usize,
    };
    for p in 0..src.planes() {
        let pw = src.plane_width(p) as usize;
        let ph = src.plane_height(p) as usize;
        let src_stride = src.stride(p);
        let dst_stride = dst.stride(p);
        let src_data = src.data(p);
        let dst_data = dst.data_mut(p);
        for y in 0..ph {
            for x in 0..pw {
                let (dx, dy) = orient.map_point(x, y, pw, ph);
                let s_off = y * src_stride + x * bpp;
                let d_off = dy * dst_stride + dx * bpp;
                dst_data[d_off..d_off + bpp].copy_from_slice(&src_data[s_off..s_off + bpp]);
            }
        }
    }
    dst
}

/// 编码器 open 失败映射：EncoderNotFound 单列（本机无 libvpx 时显式报错，
/// 不静默回退 sidecar），其余归 Encoder。
fn map_open_err(e: ffmpeg::Error) -> TranscodeError {
    if matches!(e, ffmpeg::Error::EncoderNotFound) {
        TranscodeError::EncoderNotFound("libvpx-vp9")
    } else {
        TranscodeError::Encoder(e.to_string())
    }
}

/// fps → Rational（毫秒精度，最低 1/1000 防小正数取整成 0）。
fn fps_rational(fps: f64) -> Rational {
    Rational(((fps * 1000.0).round() as i32).max(1), 1000)
}

/// 下一帧输出 pts：重缩放到输出时间基，并钳位为严格递增（last+1ms）。
/// None-pts 帧回退 last+1（首帧 0）。VFR/异常源的时间戳损坏防线。
fn next_pts(last: Option<i64>, pts: Option<i64>, from: Rational, to: Rational) -> i64 {
    match pts {
        Some(p) => {
            let scaled = p.rescale(from, to);
            last.map_or(scaled, |lp| scaled.max(lp + 1))
        }
        None => last.map_or(0, |lp| lp + 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcoder::Engine;

    #[test]
    fn fps_rational_millisecond_precision() {
        assert_eq!(fps_rational(25.0), Rational(25_000, 1000));
        assert_eq!(fps_rational(29.97), Rational(29_970, 1000));
        assert_eq!(fps_rational(0.0001), Rational(1, 1000));
    }

    #[test]
    fn video_filter_spec_combines_scale_and_fps() {
        assert_eq!(
            video_filter_spec(Some("scale=100:100"), 30.0).as_deref(),
            Some("scale=100:100,fps=30")
        );
        assert_eq!(
            video_filter_spec(Some("scale=100:100"), 0.0).as_deref(),
            Some("scale=100:100")
        );
        assert_eq!(video_filter_spec(None, 30.0).as_deref(), Some("fps=30"));
        assert_eq!(video_filter_spec(None, 0.0), None);
    }
    #[test]
    fn next_pts_monotonic_and_rescale() {
        let tb_in = Rational(1, 90000);
        // 正常重缩放：90000 基下 9000 → 100ms
        assert_eq!(next_pts(None, Some(9000), tb_in, OUT_TB), 100);
        // 回退 pts：None → last+1
        assert_eq!(next_pts(Some(100), None, tb_in, OUT_TB), 101);
        // 首帧 None-pts → 0
        assert_eq!(next_pts(None, None, tb_in, OUT_TB), 0);
        // 回退/重复帧钳位为 last+1（严格递增）
        assert_eq!(next_pts(Some(100), Some(90), tb_in, OUT_TB), 101);
        assert_eq!(next_pts(Some(100), Some(100), tb_in, OUT_TB), 101);
    }

    /// libav 集成冒烟：需 FFMPEG_DIR/PATH 环境，手动 `cargo test -- --ignored`。
    /// 不做大小/时长断言——A/B 对比由人工完成。
    #[test]
    #[ignore]
    fn inprocess_video_smoke() {
        let input = std::env::var("SMOKE_INPUT").unwrap_or_else(|_| "input/1.mp4".into());
        let mut t = Transcoder::new(crate::media::MediaFile::new(std::path::Path::new(&input)));
        t.probe().unwrap();
        t.set_output(&format!("out/_e6_smoke_{}.webm", std::process::id()));
        t.run_inprocess(|_| {}).unwrap();
        let size = std::fs::metadata(t.get_output().unwrap()).unwrap().len();
        assert!(size > 0);
    }

    #[test]
    #[ignore]
    fn inprocess_gif_smoke() {
        let mut t = Transcoder::new(crate::media::MediaFile::new(std::path::Path::new(
            "input/1.gif",
        )));
        t.probe().unwrap();
        t.set_output(&format!("out/_e6_gif_{}.webm", std::process::id()));
        t.run_inprocess(|_| {}).unwrap();
        let size = std::fs::metadata(t.get_output().unwrap()).unwrap().len();
        assert!(size > 0);
    }

    #[test]
    #[ignore]
    fn inprocess_image_smoke() {
        let mut t = Transcoder::new(crate::media::MediaFile::new(std::path::Path::new(
            "input/2024-04-10-315.png",
        )));
        t.probe().unwrap();
        t.set_output(&format!("out/_e6_img_{}.png", std::process::id()));
        t.run_inprocess(|_| {}).unwrap();
        let size = std::fs::metadata(t.get_output().unwrap()).unwrap().len();
        assert!(size > 0);
    }

    /// 图片任务永远没有 size_factor（resolve_factor 只对视频惰性初始化）；
    /// runner 依赖该不变量跳过图片超限的空转重试。
    #[test]
    #[ignore]
    fn image_has_no_size_factor_after_transcode() {
        let mut t = Transcoder::new(crate::media::MediaFile::new(std::path::Path::new(
            "input/2024-04-10-315.png",
        )));
        t.probe().unwrap();
        t.set_output(&format!("out/_e6_imgf_{}.png", std::process::id()));
        t.run_inprocess(|_| {}).unwrap();
        t.check_size().unwrap();
        assert!(t.size_factor.is_none());
    }

    #[test]
    fn zero_frame_video_is_rejected() {
        let input = std::env::temp_dir().join(format!("stp_empty_{}.mp4", std::process::id()));
        let output =
            std::env::temp_dir().join(format!("stp_empty_out_{}.webm", std::process::id()));
        let _ = std::fs::remove_file(&input);
        let _ = std::fs::remove_file(&output);
        // Y4M keeps width/height/pixel format in its header, so the MP4-named
        // fixture still has a valid video stream while exposing zero packets.
        std::fs::write(&input, b"YUV4MPEG2 W16 H16 F25:1 Ip A1:1 C420\n").unwrap();

        let mut t = Transcoder::new(crate::media::MediaFile::new(&input));
        t.media_file.set_duration(1.0);
        t.probe().unwrap();
        t.set_output(&output);
        let err = t.run_inprocess(|_| {}).unwrap_err();
        assert!(
            matches!(&err, TranscodeError::Decoder(message) if message == "no frame decoded"),
            "unexpected error: {err:?}"
        );
        assert!(
            std::fs::metadata(&output)
                .map(|meta| meta.len() == 0)
                .unwrap_or(true)
        );
        let _ = (std::fs::remove_file(input), std::fs::remove_file(output));
    }

    #[test]
    fn inprocess_video_synthetic_roundtrip() {
        let input =
            std::env::temp_dir().join(format!("stp_synth_in_{}.mp4", std::process::id()));
        let output =
            std::env::temp_dir().join(format!("stp_synth_out_{}.webm", std::process::id()));
        let _ = std::fs::remove_file(&input);
        let _ = std::fs::remove_file(&output);

        // 10 frames of 32x32 4:2:0 YUV at 25fps (32*32*3/2 = 1536 bytes per frame)
        let mut y4m = b"YUV4MPEG2 W32 H32 F25:1 Ip A1:1 C420\n".to_vec();
        let frame_bytes = vec![0x80u8; 32 * 32 * 3 / 2];
        for _ in 0..10 {
            y4m.extend_from_slice(b"FRAME\n");
            y4m.extend_from_slice(&frame_bytes);
        }
        std::fs::write(&input, &y4m).unwrap();

        let mut t = Transcoder::new(crate::media::MediaFile::new(&input));
        t.media_file.set_duration(0.4);
        t.probe().unwrap();
        t.set_output(&output);
        t.run_inprocess(|_| {}).unwrap();

        let size = std::fs::metadata(&output).unwrap().len();
        assert!(size > 0, "encoded webm must be non-empty");
        let ictx = ffmpeg::format::input(&output).unwrap();
        assert!(ictx.streams().best(ffmpeg::media::Type::Video).is_some());

        let _ = (std::fs::remove_file(input), std::fs::remove_file(output));
    }

    #[test]
    fn inprocess_force_fps_preserves_duration() {
        let input = std::env::temp_dir().join(format!("stp_fps_in_{}.mp4", std::process::id()));
        let output =
            std::env::temp_dir().join(format!("stp_fps_out_{}.webm", std::process::id()));
        let _ = std::fs::remove_file(&input);
        let _ = std::fs::remove_file(&output);

        // 50 frames at 25fps = 2.0s
        let mut y4m = b"YUV4MPEG2 W32 H32 F25:1 Ip A1:1 C420\n".to_vec();
        let frame_bytes = vec![0x80u8; 32 * 32 * 3 / 2];
        for _ in 0..50 {
            y4m.extend_from_slice(b"FRAME\n");
            y4m.extend_from_slice(&frame_bytes);
        }
        std::fs::write(&input, &y4m).unwrap();

        let mut t = Transcoder::new(crate::media::MediaFile::new(&input));
        t.media_file.set_duration(2.0);
        t.probe().unwrap();
        t.target_fps = 10.0;
        t.duration_patch = false;
        t.set_output(&output);
        t.run_inprocess(|_| {}).unwrap();

        let mut ictx = ffmpeg::format::input(&output).unwrap();
        let stream = ictx.streams().best(ffmpeg::media::Type::Video).unwrap();
        let stream_index = stream.index();
        let tb = f64::from(stream.time_base());
        let mut packets = 0usize;
        let mut max_pts_sec = 0.0f64;
        for (s, p) in ictx.packets().flatten() {
            if s.index() == stream_index {
                packets += 1;
                if let Some(pts) = p.pts() {
                    max_pts_sec = max_pts_sec.max(pts as f64 * tb);
                }
            }
        }
        assert!(
            (18..=22).contains(&packets),
            "expected ~20 packets at 10fps over 2s, got {packets}"
        );
        assert!(
            (1.5..=2.5).contains(&max_pts_sec),
            "expected max packet pts ~1.9s, got {max_pts_sec}s"
        );

        let _ = (std::fs::remove_file(input), std::fs::remove_file(output));
    }

    #[test]
    fn orientation_parses_display_matrix_rotations_and_flips() {
        let mut m = [0i32; 9];
        unsafe { ffmpeg::ffi::av_display_rotation_set(m.as_mut_ptr(), 0.0) };
        assert_eq!(Orientation::from_display_matrix(&m), Orientation::IDENTITY);

        // 90 deg CW: top-left (0,0) -> (h-1, 0)
        unsafe { ffmpeg::ffi::av_display_rotation_set(m.as_mut_ptr(), 90.0) };
        let cw90 = Orientation::from_display_matrix(&m);
        assert!(cw90.swaps_axes);
        assert_eq!(cw90.map_point(0, 0, 4, 2), (1, 0));
        assert_eq!(cw90.map_point(3, 0, 4, 2), (1, 3));
        assert_eq!(cw90.map_point(0, 1, 4, 2), (0, 0));

        // -90 deg (270 CW / 90 CCW): top-left (0,0) -> (0, w-1)
        unsafe { ffmpeg::ffi::av_display_rotation_set(m.as_mut_ptr(), -90.0) };
        let ccw90 = Orientation::from_display_matrix(&m);
        assert!(ccw90.swaps_axes);
        assert_eq!(ccw90.map_point(0, 0, 4, 2), (0, 3));
        assert_eq!(ccw90.map_point(3, 0, 4, 2), (0, 0));

        // 180 deg
        unsafe { ffmpeg::ffi::av_display_rotation_set(m.as_mut_ptr(), 180.0) };
        let rot180 = Orientation::from_display_matrix(&m);
        assert!(!rot180.swaps_axes);
        assert_eq!(rot180.map_point(0, 0, 4, 2), (3, 1));

        // horizontal flip
        unsafe {
            ffmpeg::ffi::av_display_rotation_set(m.as_mut_ptr(), 0.0);
            ffmpeg::ffi::av_display_matrix_flip(m.as_mut_ptr(), 1, 0);
        }
        let hflip = Orientation::from_display_matrix(&m);
        assert_eq!(
            hflip,
            Orientation {
                swaps_axes: false,
                flip_x: true,
                flip_y: false
            }
        );
        assert_eq!(hflip.map_point(0, 1, 4, 2), (3, 1));
    }

    #[test]
    fn transform_video_frame_rotates_rgba_and_10bit_yuv() {
        // RGBA 4x2 -> 2x4 on 90 CW
        let mut rgba = VideoFrame::new(Pixel::RGBA, 4, 2);
        let stride = rgba.stride(0);
        {
            let data = rgba.data_mut(0);
            data[0..4].copy_from_slice(&[10, 20, 30, 40]); // (0, 0)
            data[stride + 3 * 4..stride + 3 * 4 + 4].copy_from_slice(&[50, 60, 70, 80]); // (3, 1)
        }
        let mut m = [0i32; 9];
        unsafe { ffmpeg::ffi::av_display_rotation_set(m.as_mut_ptr(), 90.0) };
        let cw90 = Orientation::from_display_matrix(&m);
        let out_rgba = transform_video_frame(&rgba, cw90);
        assert_eq!((out_rgba.width(), out_rgba.height()), (2, 4));
        let o_stride = out_rgba.stride(0);
        let o_data = out_rgba.data(0);
        // (0,0) -> (1,0), (3,1) -> (0,3)
        assert_eq!(&o_data[4..8], &[10, 20, 30, 40]);
        assert_eq!(&o_data[3 * o_stride..3 * o_stride + 4], &[50, 60, 70, 80]);

        // YUV420P10LE 4x2 -> 2x4 on 90 CW (2 bytes per sample)
        let mut yuv = VideoFrame::new(Pixel::YUV420P10LE, 4, 2);
        let y_stride = yuv.stride(0);
        yuv.data_mut(0)[0..2].copy_from_slice(&0x0311u16.to_ne_bytes());
        yuv.data_mut(0)[y_stride..y_stride + 2].copy_from_slice(&0x0222u16.to_ne_bytes());
        let out_yuv = transform_video_frame(&yuv, cw90);
        assert_eq!((out_yuv.width(), out_yuv.height()), (2, 4));
        let oy = out_yuv.data(0);
        // (0,0) -> (1,0), (0,1) -> (0,0)
        assert_eq!(&oy[2..4], &0x0311u16.to_ne_bytes());
        assert_eq!(&oy[0..2], &0x0222u16.to_ne_bytes());
    }

    /// Force FPS 双引擎帧数对齐：sidecar `-r` 与 inprocess `fps` 滤镜应产出
    /// 相同帧数（用 ffprobe 计数；无 ffprobe 时跳过）。需 ffmpeg CLI 在 PATH。
    #[test]
    #[ignore]
    fn force_fps_frame_count_matches_sidecar() {
        let ffprobe = |path: &str| -> Option<u64> {
            let out = std::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-count_frames",
                    "-select_streams",
                    "v:0",
                    "-show_entries",
                    "stream=nb_read_frames",
                    "-of",
                    "csv=p=0",
                    path,
                ])
                .output()
                .ok()?;
            String::from_utf8_lossy(&out.stdout).trim().parse().ok()
        };
        let run = |engine: Engine, out: String| -> String {
            let mut t = Transcoder::new(crate::media::MediaFile::new(std::path::Path::new(
                "input/1.mp4",
            )));
            t.probe().unwrap();
            t.target_fps = 15.0;
            t.set_output(&out);
            t.run_with_progress(engine, |_| {}).unwrap();
            out
        };
        let a = run(
            Engine::Inprocess,
            format!("out/_fps_inproc_{}.webm", std::process::id()),
        );
        let b = run(
            Engine::Sidecar,
            format!("out/_fps_side_{}.webm", std::process::id()),
        );
        let (fa, fb) = (ffprobe(&a), ffprobe(&b));
        let _ = (std::fs::remove_file(&a), std::fs::remove_file(&b));
        match (fa, fb) {
            (Some(fa), Some(fb)) => {
                println!("force_fps frames: inprocess={fa} sidecar={fb}");
                assert_eq!(fa, fb, "frame count mismatch: inprocess={fa} sidecar={fb}")
            }
            _ => eprintln!("ffprobe unavailable, skipped frame count assert"),
        }
    }
}
